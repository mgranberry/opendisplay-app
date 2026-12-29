part of 'photo_editor_controller.dart';

extension _PhotoEditorSend on PhotoEditorController {
  Future<Uint8List?> _encodeRgbaToPng(
    Uint8List rgba,
    int width,
    int height,
  ) async {
    if (rgba.length != width * height * 4 || width <= 0 || height <= 0) {
      return null;
    }
    await ensureRustLibInitialized();
    return frb.encodeRgbaToPng(width: width, height: height, rgba: rgba);
  }

  Future<bool> _sendImpl() async {
    if (_disposed || !hasPhoto || isSending) return false;
    final panelSnapshot = _selectedPanel;
    final deviceKey = panelSnapshot.deviceKey;
    if (deviceKey == null) {
      _sendError = 'Select a discovered display before sending.';
      _safeNotify();
      return false;
    }
    final capturedAlgorithm = _ditherMethodId;
    final effectiveScheme = effectiveColorSchemeWire;
    final effectiveVibrance = isEffectiveMonochrome ? 0.0 : _vibrance;
    final capturedPreviewWidth = _latestPreviewWidth > 0
        ? _latestPreviewWidth
        : panelSnapshot.width;
    final capturedPreviewHeight = _latestPreviewHeight > 0
        ? _latestPreviewHeight
        : panelSnapshot.height;
    final capturedPaletteId = _paletteId ?? effectiveSchemeLabel;
    final capturedFingerprintHex = _fingerprintHex ?? '';
    final capturedPreviewRgba = _latestPreviewRgba;
    final useCustomGeometryPng =
        hasCustomGeometry &&
        _latestSourceRgba != null &&
        capturedPreviewWidth > 0 &&
        capturedPreviewHeight > 0;

    _isSending = true;
    _sendError = null;
    _sendStatusMessage = 'Sending to ${panelSnapshot.name}…';
    _safeNotify();

    try {
      final frb_ble.TransferSessionReport? report;
      if (useCustomGeometryPng &&
          _ble.canSendDirectRgba(
            deviceKey,
            width: capturedPreviewWidth,
            height: capturedPreviewHeight,
          )) {
        // Bypass synchronous `encodeRgbaToPng` on BLE sends (`OD-197`) by
        // passing exact-panel RGBA directly into Rust `BleUploadSessionRequest`.
        report = await _ble.sendUploadWithRoute(
          deviceKeyOverride: deviceKey,
          refreshMode: effectiveRefreshMode,
          algorithm: capturedAlgorithm,
          colorSchemeWire: effectiveScheme,
          driveMode: _selectedDriveMode,
          rgba: _latestSourceRgba,
          rgbaWidth: capturedPreviewWidth,
          rgbaHeight: capturedPreviewHeight,
          rotationDeg: 0,
          fitMode: 'stretch',
          contrast: _contrast,
          exposure: _exposure,
          saturation: _saturation,
          toneMapKnee: 0.0,
          autoContrast: _autoContrast,
          gamma: _gamma,
          shadowBoost: _shadowBoost,
          highlightCompress: _highlightCompress,
          vibrance: effectiveVibrance,
          sharpen: _sharpen,
          mattePx: _mattePx,
          trigger: 'photo_editor',
        );
      } else {
        Uint8List? sendBytes = _encodedBytes;
        var sendRotation = _rotationDeg;
        var sendFitMode = _fitMode;
        if (useCustomGeometryPng) {
          final png = await _encodeRgbaToPng(
            _latestSourceRgba!,
            capturedPreviewWidth,
            capturedPreviewHeight,
          );
          if (png != null && png.isNotEmpty) {
            sendBytes = png;
            sendRotation = 0;
            sendFitMode = 'stretch';
          }
        }
        report = await _ble.sendTestPattern(
          deviceKeyOverride: deviceKey,
          refreshMode: effectiveRefreshMode,
          algorithm: capturedAlgorithm,
          colorSchemeWire: effectiveScheme,
          driveMode: _selectedDriveMode,
          encodedImage: sendBytes,
          rotationDeg: sendRotation,
          fitMode: sendFitMode,
          contrast: _contrast,
          exposure: _exposure,
          saturation: _saturation,
          toneMapKnee: 0.0,
          autoContrast: _autoContrast,
          gamma: _gamma,
          shadowBoost: _shadowBoost,
          highlightCompress: _highlightCompress,
          vibrance: effectiveVibrance,
          sharpen: _sharpen,
          mattePx: _mattePx,
          trigger: 'photo_editor',
        );
      }
      if (_disposed) return false;
      _lastSendReport = report;
      final ok = report != null && report.outcome == 'completed';
      if (ok) {
        _sendStatusMessage = 'Sent to ${panelSnapshot.name}';
        await onSendCompleted?.call(
          deviceKey: deviceKey,
          width: capturedPreviewWidth,
          height: capturedPreviewHeight,
          colorSchemeWire: effectiveScheme,
          algorithm: capturedAlgorithm,
          paletteId: capturedPaletteId,
          fingerprintHex: capturedFingerprintHex,
          previewRgba: capturedPreviewRgba,
        );
      } else if (report != null && report.outcome == 'cancelled') {
        _sendError = null;
        _sendStatusMessage = null;
      } else {
        _sendError = report?.error ?? 'Send ${report?.outcome ?? "failed"}';
        _sendStatusMessage = null;
      }
      return ok;
    } catch (err) {
      if (!_disposed) {
        _sendError = formatStudioError(err, context: 'editor.send');
        _sendStatusMessage = null;
      }
      return false;
    } finally {
      if (!_disposed) {
        _isSending = false;
        _safeNotify();
      }
    }
  }

  Future<frb_ble.TransferSessionReport?> _sendPreCroppedRgbaImpl({
    required int width,
    required int height,
    required Uint8List croppedRgba,
    required Uint8List previewRgba,
    required String fingerprintHex,
    String? refreshModeOverride,
  }) async {
    if (_disposed || isSending) return null;
    final panelSnapshot = _selectedPanel;
    final deviceKey = panelSnapshot.deviceKey;
    if (deviceKey == null) {
      throw StateError('Select a discovered display before sending.');
    }
    final useDirectRgba =
        croppedRgba.length == width * height * 4 &&
        _ble.canSendDirectRgba(deviceKey, width: width, height: height);
    Uint8List? png;
    if (!useDirectRgba) {
      png = await _encodeRgbaToPng(croppedRgba, width, height);
      if (png == null || png.isEmpty) {
        throw StateError('Failed to encode cropped panel frame.');
      }
    }
    final capturedAlgorithm = _ditherMethodId;
    final effectiveScheme = effectiveColorSchemeWire;
    final effectiveVibrance = isEffectiveMonochrome ? 0.0 : _vibrance;
    final capturedPaletteId = _paletteId ?? effectiveSchemeLabel;

    _isSending = true;
    _sendError = null;
    _sendStatusMessage = 'Sending to ${panelSnapshot.name}…';
    _safeNotify();
    try {
      final report = useDirectRgba
          ? await _ble.sendUploadWithRoute(
              deviceKeyOverride: deviceKey,
              refreshMode: refreshModeOverride ?? effectiveRefreshMode,
              algorithm: capturedAlgorithm,
              colorSchemeWire: effectiveScheme,
              driveMode: _selectedDriveMode,
              rgba: croppedRgba,
              rgbaWidth: width,
              rgbaHeight: height,
              rotationDeg: 0,
              fitMode: 'stretch',
              contrast: _contrast,
              exposure: _exposure,
              saturation: _saturation,
              toneMapKnee: 0.0,
              autoContrast: _autoContrast,
              gamma: _gamma,
              shadowBoost: _shadowBoost,
              highlightCompress: _highlightCompress,
              vibrance: effectiveVibrance,
              sharpen: _sharpen,
              mattePx: _mattePx,
              trigger: 'flick_send',
            )
          : await _ble.sendTestPattern(
              deviceKeyOverride: deviceKey,
              refreshMode: refreshModeOverride ?? effectiveRefreshMode,
              algorithm: capturedAlgorithm,
              colorSchemeWire: effectiveScheme,
              driveMode: _selectedDriveMode,
              encodedImage: png,
              rotationDeg: 0,
              fitMode: 'stretch',
              contrast: _contrast,
              exposure: _exposure,
              saturation: _saturation,
              toneMapKnee: 0.0,
              autoContrast: _autoContrast,
              gamma: _gamma,
              shadowBoost: _shadowBoost,
              highlightCompress: _highlightCompress,
              vibrance: effectiveVibrance,
              sharpen: _sharpen,
              mattePx: _mattePx,
              trigger: 'flick_send',
            );
      if (_disposed) return report;
      _lastSendReport = report;
      if (report != null && report.outcome == 'completed') {
        _sendStatusMessage = 'Sent to ${panelSnapshot.name}';
        await onSendCompleted?.call(
          deviceKey: deviceKey,
          width: width,
          height: height,
          colorSchemeWire: effectiveScheme,
          algorithm: capturedAlgorithm,
          paletteId: capturedPaletteId,
          fingerprintHex: fingerprintHex,
          previewRgba: previewRgba,
        );
      } else if (report != null && report.outcome == 'cancelled') {
        _sendError = null;
        _sendStatusMessage = null;
      } else {
        _sendError = report?.error ?? 'Send ${report?.outcome ?? "failed"}';
        _sendStatusMessage = null;
      }
      return report;
    } finally {
      if (!_disposed) {
        _isSending = false;
        _safeNotify();
      }
    }
  }
}
