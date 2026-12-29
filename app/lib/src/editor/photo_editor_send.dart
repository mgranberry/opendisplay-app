part of 'photo_editor_controller.dart';

/// Immutable snapshot of every target, pixel buffer, and tone/geometry/drive
/// parameter captured synchronously before any `await` in a send attempt.
@immutable
class _SendAttemptSnapshot {
  const _SendAttemptSnapshot({
    required this.attemptId,
    required this.deviceKey,
    required this.panelName,
    required this.refreshMode,
    required this.algorithm,
    required this.colorSchemeWire,
    required this.driveMode,
    required this.encodedBytes,
    required this.sourceRgba,
    required this.previewRgba,
    required this.width,
    required this.height,
    required this.rotationDeg,
    required this.fitMode,
    required this.contrast,
    required this.exposure,
    required this.saturation,
    required this.autoContrast,
    required this.gamma,
    required this.shadowBoost,
    required this.highlightCompress,
    required this.vibrance,
    required this.sharpen,
    required this.mattePx,
    required this.paletteId,
    required this.fingerprintHex,
    required this.useCustomGeometryPng,
    required this.trigger,
  });

  final int attemptId;
  final String deviceKey;
  final String panelName;
  final String refreshMode;
  final String algorithm;
  final int colorSchemeWire;
  final int? driveMode;
  final Uint8List? encodedBytes;
  final Uint8List? sourceRgba;
  final Uint8List? previewRgba;
  final int width;
  final int height;
  final int rotationDeg;
  final String fitMode;
  final double contrast;
  final double exposure;
  final double saturation;
  final bool autoContrast;
  final double gamma;
  final double shadowBoost;
  final double highlightCompress;
  final double vibrance;
  final double sharpen;
  final int mattePx;
  final String paletteId;
  final String fingerprintHex;
  final bool useCustomGeometryPng;
  final String trigger;
}

extension _PhotoEditorSend on PhotoEditorController {
  Future<Uint8List?> _encodeRgbaToPng(
    Uint8List rgba,
    int width,
    int height,
  ) async {
    if (rgba.length != width * height * 4 || width <= 0 || height <= 0) {
      return null;
    }
    final override = _encodeRgbaToPngOverride;
    if (override != null) {
      return override(rgba, width, height);
    }
    await ensureRustLibInitialized();
    return frb.encodeRgbaToPng(width: width, height: height, rgba: rgba);
  }

  bool _isAttemptPrepCancelled(int attemptId) =>
      _disposed || _cancelledPrepAttemptId == attemptId;

  Future<bool> _sendImpl() async {
    if (_disposed || !hasPhoto || isSending || isSendBlockedByPendingRender) {
      return false;
    }
    final panelSnapshot = _selectedPanel;
    final deviceKey = panelSnapshot.deviceKey;
    if (deviceKey == null) {
      _sendError = 'Select a discovered display before sending.';
      _safeNotify();
      return false;
    }

    // Latch single-flight busy state and snapshot every mutable parameter
    // synchronously BEFORE the first `await`.
    _isSending = true;
    _isPreparingSend = true;
    final attemptId = ++_activeSendAttemptId;
    final width = _latestPreviewWidth > 0
        ? _latestPreviewWidth
        : panelSnapshot.width;
    final height = _latestPreviewHeight > 0
        ? _latestPreviewHeight
        : panelSnapshot.height;
    final snap = _SendAttemptSnapshot(
      attemptId: attemptId,
      deviceKey: deviceKey,
      panelName: panelSnapshot.name,
      refreshMode: effectiveRefreshMode,
      algorithm: _ditherMethodId,
      colorSchemeWire: effectiveColorSchemeWire,
      driveMode: _selectedDriveMode,
      encodedBytes: _encodedBytes,
      sourceRgba: _latestSourceRgba,
      previewRgba: _latestPreviewRgba,
      width: width,
      height: height,
      rotationDeg: _rotationDeg,
      fitMode: _fitMode,
      contrast: _contrast,
      exposure: _exposure,
      saturation: _saturation,
      autoContrast: _autoContrast,
      gamma: _gamma,
      shadowBoost: _shadowBoost,
      highlightCompress: _highlightCompress,
      vibrance: isEffectiveMonochrome ? 0.0 : _vibrance,
      sharpen: _sharpen,
      mattePx: _mattePx,
      paletteId: _paletteId ?? effectiveSchemeLabel,
      fingerprintHex: _fingerprintHex ?? '',
      useCustomGeometryPng:
          hasCustomGeometry &&
          _latestSourceRgba != null &&
          width > 0 &&
          height > 0,
      trigger: 'photo_editor',
    );
    _sendError = null;
    _sendStatusMessage = 'Sending to ${snap.panelName}…';
    _safeNotify();

    try {
      final frb_ble.TransferSessionReport? report;
      if (snap.useCustomGeometryPng &&
          _ble.canSendDirectRgba(
            snap.deviceKey,
            width: snap.width,
            height: snap.height,
          )) {
        if (_isAttemptPrepCancelled(snap.attemptId)) {
          _sendError = null;
          _sendStatusMessage = null;
          return false;
        }
        _isPreparingSend = false;
        // Bypass synchronous `encodeRgbaToPng` on BLE sends (`OD-197`) by
        // passing exact-panel RGBA directly into Rust `BleUploadSessionRequest`.
        report = await _ble.sendUploadWithRoute(
          deviceKeyOverride: snap.deviceKey,
          refreshMode: snap.refreshMode,
          algorithm: snap.algorithm,
          colorSchemeWire: snap.colorSchemeWire,
          driveMode: snap.driveMode,
          rgba: snap.sourceRgba,
          rgbaWidth: snap.width,
          rgbaHeight: snap.height,
          rotationDeg: 0,
          fitMode: 'stretch',
          contrast: snap.contrast,
          exposure: snap.exposure,
          saturation: snap.saturation,
          toneMapKnee: 0.0,
          autoContrast: snap.autoContrast,
          gamma: snap.gamma,
          shadowBoost: snap.shadowBoost,
          highlightCompress: snap.highlightCompress,
          vibrance: snap.vibrance,
          sharpen: snap.sharpen,
          mattePx: snap.mattePx,
          trigger: snap.trigger,
        );
      } else {
        Uint8List? sendBytes = snap.encodedBytes;
        var sendRotation = snap.rotationDeg;
        var sendFitMode = snap.fitMode;
        if (snap.useCustomGeometryPng) {
          final png = await _encodeRgbaToPng(
            snap.sourceRgba!,
            snap.width,
            snap.height,
          );
          if (_isAttemptPrepCancelled(snap.attemptId)) {
            if (!_disposed) {
              _sendError = null;
              _sendStatusMessage = null;
            }
            return false;
          }
          if (png != null && png.isNotEmpty) {
            sendBytes = png;
            sendRotation = 0;
            sendFitMode = 'stretch';
          }
        }
        if (_isAttemptPrepCancelled(snap.attemptId)) {
          if (!_disposed) {
            _sendError = null;
            _sendStatusMessage = null;
          }
          return false;
        }
        _isPreparingSend = false;
        report = await _ble.sendTestPattern(
          deviceKeyOverride: snap.deviceKey,
          refreshMode: snap.refreshMode,
          algorithm: snap.algorithm,
          colorSchemeWire: snap.colorSchemeWire,
          driveMode: snap.driveMode,
          encodedImage: sendBytes,
          rotationDeg: sendRotation,
          fitMode: sendFitMode,
          contrast: snap.contrast,
          exposure: snap.exposure,
          saturation: snap.saturation,
          toneMapKnee: 0.0,
          autoContrast: snap.autoContrast,
          gamma: snap.gamma,
          shadowBoost: snap.shadowBoost,
          highlightCompress: snap.highlightCompress,
          vibrance: snap.vibrance,
          sharpen: snap.sharpen,
          mattePx: snap.mattePx,
          trigger: snap.trigger,
        );
      }
      if (_disposed) return false;
      _lastSendReport = report;
      final ok = report != null && report.outcome == 'completed';
      if (ok) {
        _sendStatusMessage = 'Sent to ${snap.panelName}';
        await onSendCompleted?.call(
          deviceKey: snap.deviceKey,
          width: snap.width,
          height: snap.height,
          colorSchemeWire: snap.colorSchemeWire,
          algorithm: snap.algorithm,
          paletteId: snap.paletteId,
          fingerprintHex: snap.fingerprintHex,
          previewRgba: snap.previewRgba,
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
      _isPreparingSend = false;
      if (_cancelledPrepAttemptId == attemptId) {
        _cancelledPrepAttemptId = null;
      }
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

    // Latch single-flight busy state and capture an immutable snapshot
    // synchronously BEFORE `await _encodeRgbaToPng(...)` so double-taps cannot
    // race and live slider edits cannot mutate the in-flight upload.
    _isSending = true;
    _isPreparingSend = true;
    final attemptId = ++_activeSendAttemptId;
    final snap = _SendAttemptSnapshot(
      attemptId: attemptId,
      deviceKey: deviceKey,
      panelName: panelSnapshot.name,
      refreshMode: refreshModeOverride ?? effectiveRefreshMode,
      algorithm: _ditherMethodId,
      colorSchemeWire: effectiveColorSchemeWire,
      driveMode: _selectedDriveMode,
      encodedBytes: null,
      sourceRgba: croppedRgba,
      previewRgba: previewRgba,
      width: width,
      height: height,
      rotationDeg: 0,
      fitMode: 'stretch',
      contrast: _contrast,
      exposure: _exposure,
      saturation: _saturation,
      autoContrast: _autoContrast,
      gamma: _gamma,
      shadowBoost: _shadowBoost,
      highlightCompress: _highlightCompress,
      vibrance: isEffectiveMonochrome ? 0.0 : _vibrance,
      sharpen: _sharpen,
      mattePx: _mattePx,
      paletteId: _paletteId ?? effectiveSchemeLabel,
      fingerprintHex: fingerprintHex,
      useCustomGeometryPng: false,
      trigger: 'flick_send',
    );
    _sendError = null;
    _sendStatusMessage = 'Sending to ${snap.panelName}…';
    _safeNotify();

    try {
      final useDirectRgba =
          snap.sourceRgba!.length == snap.width * snap.height * 4 &&
          _ble.canSendDirectRgba(
            snap.deviceKey,
            width: snap.width,
            height: snap.height,
          );
      Uint8List? png;
      if (!useDirectRgba) {
        png = await _encodeRgbaToPng(snap.sourceRgba!, snap.width, snap.height);
        if (_isAttemptPrepCancelled(snap.attemptId)) {
          if (!_disposed) {
            _sendError = null;
            _sendStatusMessage = null;
          }
          return null;
        }
        if (png == null || png.isEmpty) {
          throw StateError('Failed to encode cropped panel frame.');
        }
      }
      if (_isAttemptPrepCancelled(snap.attemptId)) {
        if (!_disposed) {
          _sendError = null;
          _sendStatusMessage = null;
        }
        return null;
      }
      _isPreparingSend = false;

      final report = useDirectRgba
          ? await _ble.sendUploadWithRoute(
              deviceKeyOverride: snap.deviceKey,
              refreshMode: snap.refreshMode,
              algorithm: snap.algorithm,
              colorSchemeWire: snap.colorSchemeWire,
              driveMode: snap.driveMode,
              rgba: snap.sourceRgba,
              rgbaWidth: snap.width,
              rgbaHeight: snap.height,
              rotationDeg: snap.rotationDeg,
              fitMode: snap.fitMode,
              contrast: snap.contrast,
              exposure: snap.exposure,
              saturation: snap.saturation,
              toneMapKnee: 0.0,
              autoContrast: snap.autoContrast,
              gamma: snap.gamma,
              shadowBoost: snap.shadowBoost,
              highlightCompress: snap.highlightCompress,
              vibrance: snap.vibrance,
              sharpen: snap.sharpen,
              mattePx: snap.mattePx,
              trigger: snap.trigger,
            )
          : await _ble.sendTestPattern(
              deviceKeyOverride: snap.deviceKey,
              refreshMode: snap.refreshMode,
              algorithm: snap.algorithm,
              colorSchemeWire: snap.colorSchemeWire,
              driveMode: snap.driveMode,
              encodedImage: png,
              rotationDeg: snap.rotationDeg,
              fitMode: snap.fitMode,
              contrast: snap.contrast,
              exposure: snap.exposure,
              saturation: snap.saturation,
              toneMapKnee: 0.0,
              autoContrast: snap.autoContrast,
              gamma: snap.gamma,
              shadowBoost: snap.shadowBoost,
              highlightCompress: snap.highlightCompress,
              vibrance: snap.vibrance,
              sharpen: snap.sharpen,
              mattePx: snap.mattePx,
              trigger: snap.trigger,
            );
      if (_disposed) return report;
      _lastSendReport = report;
      if (report != null && report.outcome == 'completed') {
        _sendStatusMessage = 'Sent to ${snap.panelName}';
        await onSendCompleted?.call(
          deviceKey: snap.deviceKey,
          width: snap.width,
          height: snap.height,
          colorSchemeWire: snap.colorSchemeWire,
          algorithm: snap.algorithm,
          paletteId: snap.paletteId,
          fingerprintHex: snap.fingerprintHex,
          previewRgba: snap.previewRgba,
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
      _isPreparingSend = false;
      if (_cancelledPrepAttemptId == attemptId) {
        _cancelledPrepAttemptId = null;
      }
      if (!_disposed) {
        _isSending = false;
        _safeNotify();
      }
    }
  }
}
