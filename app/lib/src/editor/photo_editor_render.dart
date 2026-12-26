part of 'photo_editor_controller.dart';

extension _PhotoEditorRenderAndSend on PhotoEditorController {
  static const int _kThumbWidth = 96;
  static const int _kThumbHeight = 72;

  Future<BigInt?> _ensurePreviewSurface(int width, int height) async {
    if (!_useNativePreviewSurface || !_surfaceClient.isSupported) return null;
    final existing = _previewTextureId;
    if (existing != null) {
      if (_previewTextureWidth == width && _previewTextureHeight == height) {
        return BigInt.from(existing);
      }
      final resized = await _surfaceClient.resize(
        textureId: existing,
        width: width,
        height: height,
      );
      if (_disposed) return null;
      if (resized) {
        _previewTextureWidth = width;
        _previewTextureHeight = height;
        return BigInt.from(existing);
      }
      _previewTextureId = null;
      _hasTextureFrame = false;
      unawaited(_surfaceClient.dispose(existing));
    }
    final created = await _surfaceClient.create(width: width, height: height);
    if (_disposed) {
      if (created != null) unawaited(_surfaceClient.dispose(created));
      return null;
    }
    if (created == null) return null;
    _previewTextureId = created;
    _previewTextureWidth = width;
    _previewTextureHeight = height;
    return BigInt.from(created);
  }

  Future<void> _pumpThumbnailRenders() async {
    if (_disposed || _thumbsInFlight || !_thumbsPending) return;
    _thumbsPhase = const _ThumbsInFlight(hasPending: true);
    try {
      while (!_disposed && _thumbsPending) {
        final batchGen = _thumbGeneration;
        _setThumbsPending(false);
        final bytes = _encodedBytes;
        if (bytes == null || bytes.isEmpty) break;
        final effectiveScheme = effectiveColorSchemeWire;
        final effectiveVibrance = isEffectiveMonochrome ? 0.0 : _vibrance;
        final panel = _selectedPanel;

        for (final card in kDesktopAlgorithmCards) {
          if (_disposed || batchGen != _thumbGeneration) break;
          try {
            final res = await _renderEncoded(
              frb.EncodedPreviewRequest(
                generation: batchGen,
                width: _kThumbWidth,
                height: _kThumbHeight,
                bytes: bytes,
                colorSchemeWire: effectiveScheme,
                paletteName: null,
                deviceKey: panel.deviceKey,
                driveMode: _selectedDriveMode,
                algorithm: card.id,
                rotationDeg: _rotationDeg,
                fitMode: _fitMode,
                contrast: _contrast,
                exposure: _exposure,
                saturation: _saturation,
                autoContrast: _autoContrast,
                toneMapKnee: 0.0,
                gamma: _gamma,
                shadowBoost: _shadowBoost,
                highlightCompress: _highlightCompress,
                vibrance: effectiveVibrance,
                sharpen: _sharpen,
                mattePx: 0,
                refineDithering: false,
                dbsMaxPasses: 0,
                targetSurfaceId: null,
              ),
            );
            if (_disposed ||
                batchGen != _thumbGeneration ||
                res.generation != batchGen) {
              break;
            }
            if (res.previewRgba.isNotEmpty) {
              _latestThumbRgba[card.id] = res.previewRgba;
              _thumbSlots[card.id]?.update(
                pixels: res.previewRgba,
                width: res.width,
                height: res.height,
                generation: batchGen,
                currentSourceGeneration: () => _thumbGeneration,
              );
            }
          } catch (_) {
            // Non-fatal: individual mini-thumbnail falls back to placeholder.
          }
        }
        if (!_disposed && batchGen == _thumbGeneration) {
          _safeNotify();
        }
      }
    } finally {
      _thumbsPhase = _thumbsPending
          ? const _ThumbsPending()
          : const _ThumbsIdle();
      if (!_thumbsPending) {
        final drain = _thumbDrainCompleter;
        _thumbDrainCompleter = null;
        if (drain != null && !drain.isCompleted) {
          drain.complete();
        }
      }
    }
  }

  Future<void> _dispatchRender(
    BigInt requestGen, {
    required bool refinePass,
  }) async {
    if (_disposed || requestGen != _generation) return;
    final bytes = _encodedBytes;
    if (bytes == null || bytes.isEmpty) return;

    final panel = _selectedPanel;
    final reqRotationDeg = _rotationDeg;
    final reqUserRotationDeg = _userRotationDeg;
    final reqFlipH = _flipHorizontal;
    final reqFlipV = _flipVertical;
    final surfaceId = await _ensurePreviewSurface(panel.width, panel.height);
    if (_disposed || requestGen != _generation) return;
    final currentKey = (panel.width, panel.height, _rotationDeg, _fitMode);
    final usableHandle =
        (_sourceHandle != null && _sourceHandleKey == currentKey)
        ? _sourceHandle
        : null;
    final effectiveScheme = effectiveColorSchemeWire;
    final effectiveVibrance = isEffectiveMonochrome ? 0.0 : _vibrance;
    final useRefine = refinePass && _refineDithering && _dbsPasses > 0;
    final dbsMaxPasses = useRefine ? _dbsPasses : 0;
    final sw = Stopwatch()..start();

    try {
      frb.PreviewResponse res;
      if (hasCustomGeometry) {
        res = await _renderSmartCropEncoded(
          frb.SmartCropEncodedPreviewRequest(
            generation: requestGen,
            bytes: bytes,
            targetWidth: panel.width,
            targetHeight: panel.height,
            colorSchemeWire: effectiveScheme,
            paletteName: null,
            deviceKey: panel.deviceKey,
            driveMode: _selectedDriveMode,
            algorithm: _ditherMethodId,
            deviceRotationDeg: _rotationDeg,
            userRotationDeg: _userRotationDeg,
            flipHorizontal: _flipHorizontal,
            flipVertical: _flipVertical,
            fitMode: _fitMode,
            aspectPreset: _aspectPreset,
            manualCrop: _manualCropRect == null
                ? null
                : frb.SmartCropRectDto(
                    x: _manualCropRect!.x,
                    y: _manualCropRect!.y,
                    width: _manualCropRect!.width,
                    height: _manualCropRect!.height,
                  ),
            saliencyFraming: _saliencyFraming,
            contrast: _contrast,
            exposure: _exposure,
            saturation: _saturation,
            autoContrast: _autoContrast,
            toneMapKnee: 0.0,
            gamma: _gamma,
            shadowBoost: _shadowBoost,
            highlightCompress: _highlightCompress,
            vibrance: effectiveVibrance,
            sharpen: _sharpen,
            mattePx: _mattePx,
            refineDithering: useRefine,
            dbsMaxPasses: dbsMaxPasses,
            targetSurfaceId: surfaceId,
          ),
        );
      } else if (usableHandle != null) {
        try {
          res = await _renderRgba(
            frb.PreviewRequest(
              generation: requestGen,
              width: panel.width,
              height: panel.height,
              rgba: Uint8List(0),
              colorSchemeWire: effectiveScheme,
              paletteName: null,
              deviceKey: panel.deviceKey,
              driveMode: _selectedDriveMode,
              algorithm: _ditherMethodId,
              contrast: _contrast,
              exposure: _exposure,
              saturation: _saturation,
              autoContrast: _autoContrast,
              toneMapKnee: 0.0,
              gamma: _gamma,
              shadowBoost: _shadowBoost,
              highlightCompress: _highlightCompress,
              vibrance: effectiveVibrance,
              sharpen: _sharpen,
              mattePx: _mattePx,
              refineDithering: useRefine,
              dbsMaxPasses: dbsMaxPasses,
              sourceHandle: usableHandle,
              targetSurfaceId: surfaceId,
            ),
          );
        } catch (_) {
          _invalidateSourceHandle();
          res = await _renderEncodedFallback(
            requestGen,
            bytes,
            panel,
            effectiveVibrance,
            useRefine: useRefine,
            dbsMaxPasses: dbsMaxPasses,
            targetSurfaceId: surfaceId,
          );
        }
      } else {
        res = await _renderEncodedFallback(
          requestGen,
          bytes,
          panel,
          effectiveVibrance,
          useRefine: useRefine,
          dbsMaxPasses: dbsMaxPasses,
          targetSurfaceId: surfaceId,
        );
      }

      sw.stop();
      if (_disposed || res.generation != _generation) return;
      _acceptRenderOutput(
        width: res.width,
        height: res.height,
        generation: res.generation,
        previewRgba: res.previewRgba,
        wroteNativeSurface: surfaceId != null && res.previewRgba.isEmpty,
        sourceRgba: res.sourceRgba,
        sourceHandle: res.sourceHandle,
        handleKey: currentKey,
        renderedRotationDeg: reqRotationDeg,
        renderedUserRotationDeg: reqUserRotationDeg,
        renderedFlipHorizontal: reqFlipH,
        renderedFlipVertical: reqFlipV,
        elapsedMs: sw.elapsedMilliseconds,
        paletteId: res.paletteId,
        paletteMeasured:
            res.paletteId.contains('measured') ||
            res.paletteId.contains('spectra') ||
            res.paletteId.contains('e6'),
        fingerprintHex: res.fingerprintHex,
      );
    } catch (err) {
      if (_disposed || requestGen != _generation) return;
      _isRendering = false;
      _renderError = err.toString();
      _safeNotify();
    }
  }

  Future<frb.PreviewResponse> _renderEncodedFallback(
    BigInt requestGen,
    Uint8List bytes,
    EditorPanelTarget panel,
    double effectiveVibrance, {
    required bool useRefine,
    required int dbsMaxPasses,
    required BigInt? targetSurfaceId,
  }) {
    return _renderEncoded(
      frb.EncodedPreviewRequest(
        generation: requestGen,
        width: panel.width,
        height: panel.height,
        bytes: bytes,
        colorSchemeWire: effectiveColorSchemeWire,
        paletteName: null,
        deviceKey: panel.deviceKey,
        driveMode: _selectedDriveMode,
        algorithm: _ditherMethodId,
        rotationDeg: _rotationDeg,
        fitMode: _fitMode,
        contrast: _contrast,
        exposure: _exposure,
        saturation: _saturation,
        autoContrast: _autoContrast,
        toneMapKnee: 0.0,
        gamma: _gamma,
        shadowBoost: _shadowBoost,
        highlightCompress: _highlightCompress,
        vibrance: effectiveVibrance,
        sharpen: _sharpen,
        mattePx: _mattePx,
        refineDithering: useRefine,
        dbsMaxPasses: dbsMaxPasses,
        targetSurfaceId: targetSurfaceId,
      ),
    );
  }

  void _acceptRenderOutput({
    required int width,
    required int height,
    required BigInt generation,
    required Uint8List previewRgba,
    required bool wroteNativeSurface,
    required Uint8List? sourceRgba,
    required BigInt? sourceHandle,
    required (int, int, int, String) handleKey,
    required int renderedRotationDeg,
    required double renderedUserRotationDeg,
    required bool renderedFlipHorizontal,
    required bool renderedFlipVertical,
    required int elapsedMs,
    required String paletteId,
    required bool paletteMeasured,
    required String fingerprintHex,
  }) {
    if (sourceHandle != null && !hasCustomGeometry) {
      _sourceHandle = sourceHandle;
      _sourceHandleKey = handleKey;
    }
    _renderedRotationDeg = renderedRotationDeg;
    _renderedUserRotationDeg = renderedUserRotationDeg;
    _renderedFlipHorizontal = renderedFlipHorizontal;
    _renderedFlipVertical = renderedFlipVertical;
    _elapsedMs = elapsedMs;
    _paletteId = paletteId;
    _paletteMeasured = paletteMeasured;
    _fingerprintHex = fingerprintHex;
    _latestPreviewRgba = previewRgba.isNotEmpty ? previewRgba : null;
    _latestSourceRgba = (sourceRgba != null && sourceRgba.isNotEmpty)
        ? sourceRgba
        : null;
    _latestPreviewWidth = width;
    _latestPreviewHeight = height;
    _isRendering = false;
    _renderError = null;

    if (wroteNativeSurface) {
      _hasTextureFrame = true;
    } else if (previewRgba.isNotEmpty) {
      _previewSlot.update(
        pixels: previewRgba,
        width: width,
        height: height,
        generation: generation,
        currentSourceGeneration: () => _generation,
      );
    }
    if (sourceRgba != null && sourceRgba.isNotEmpty) {
      _sourceDecodeGen = _sourceDecodeGen + BigInt.one;
      final srcGen = _sourceDecodeGen;
      _sourceSlot.update(
        pixels: sourceRgba,
        width: width,
        height: height,
        generation: srcGen,
        currentSourceGeneration: () => _sourceDecodeGen,
      );
    }
    _safeNotify();
  }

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
      final report = await _ble.sendTestPattern(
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
      } else {
        _sendError = report?.error ?? 'Send ${report?.outcome ?? "failed"}';
        _sendStatusMessage = null;
      }
      return ok;
    } catch (err) {
      if (!_disposed) {
        _sendError = err.toString();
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
    final png = await _encodeRgbaToPng(croppedRgba, width, height);
    if (png == null || png.isEmpty) {
      throw StateError('Failed to encode cropped panel frame.');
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
      final report = await _ble.sendTestPattern(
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
