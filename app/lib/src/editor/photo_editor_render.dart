part of 'photo_editor_controller.dart';

extension _PhotoEditorRenderAndSend on PhotoEditorController {
  Future<void> _dispatchRender(BigInt requestGen) async {
    if (_disposed || requestGen != _generation) return;
    final bytes = _encodedBytes;
    if (bytes == null || bytes.isEmpty) return;

    final panel = _selectedPanel;
    final currentKey = (panel.width, panel.height, _rotationDeg, _fitMode);
    final usableHandle =
        (_sourceHandle != null && _sourceHandleKey == currentKey)
        ? _sourceHandle
        : null;
    final effectiveVibrance = panel.isMonochrome ? 0.0 : _vibrance;
    final sw = Stopwatch()..start();

    try {
      if (isLabMethodSelected) {
        final labParams = frb_lab.DitherLabParams(
          gamma: _gamma,
          vibrance: effectiveVibrance,
          sharpen: _sharpen,
          contrast: _contrast,
          autoContrast: _autoContrast,
          edgeWeight: 0.0,
          dbsPasses: _refineDithering ? _dbsPasses : 0,
          mattePx: _mattePx,
        );
        frb_lab.DitherLabRenderResponse res;
        try {
          res = await _renderLab(
            frb_lab.DitherLabRenderRequest(
              generation: requestGen,
              width: panel.width,
              height: panel.height,
              colorSchemeWire: panel.colorSchemeWire,
              paletteName: null,
              methodId: _ditherMethodId,
              params: labParams,
              rotationDeg: _rotationDeg,
              fitMode: _fitMode,
              sourceHandle: usableHandle,
              encodedBytes: usableHandle == null ? bytes : Uint8List(0),
              rgba: Uint8List(0),
            ),
          );
        } catch (_) {
          if (usableHandle == null) rethrow;
          _invalidateSourceHandle();
          res = await _renderLab(
            frb_lab.DitherLabRenderRequest(
              generation: requestGen,
              width: panel.width,
              height: panel.height,
              colorSchemeWire: panel.colorSchemeWire,
              paletteName: null,
              methodId: _ditherMethodId,
              params: labParams,
              rotationDeg: _rotationDeg,
              fitMode: _fitMode,
              sourceHandle: null,
              encodedBytes: bytes,
              rgba: Uint8List(0),
            ),
          );
        }
        if (_disposed || res.generation != _generation) return;
        _acceptRenderOutput(
          width: res.width,
          height: res.height,
          generation: res.generation,
          previewRgba: res.previewRgba,
          sourceRgba: res.sourceRgba,
          sourceHandle: res.sourceHandle,
          handleKey: currentKey,
          elapsedMs: res.elapsedMs,
          paletteId: res.paletteId,
          paletteMeasured: res.paletteMeasured,
          fingerprintHex: res.fingerprintHex,
        );
        return;
      }

      frb.PreviewResponse res;
      if (hasCustomGeometry) {
        res = await _renderSmartCropEncoded(
          frb.SmartCropEncodedPreviewRequest(
            generation: requestGen,
            bytes: bytes,
            targetWidth: panel.width,
            targetHeight: panel.height,
            colorSchemeWire: panel.colorSchemeWire,
            paletteName: null,
            algorithm: _ditherMethodId,
            deviceRotationDeg: _rotationDeg,
            userRotationDeg: _userRotationDeg,
            flipHorizontal: _flipHorizontal,
            flipVertical: _flipVertical,
            fitMode: _fitMode,
            aspectPreset: 'panel',
            manualCrop: null,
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
            refineDithering: _refineDithering,
            dbsMaxPasses: _refineDithering ? _dbsPasses : 0,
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
              colorSchemeWire: panel.colorSchemeWire,
              paletteName: null,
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
              refineDithering: _refineDithering,
              dbsMaxPasses: _refineDithering ? _dbsPasses : 0,
              sourceHandle: usableHandle,
            ),
          );
        } catch (_) {
          _invalidateSourceHandle();
          res = await _renderEncodedFallback(
            requestGen,
            bytes,
            panel,
            effectiveVibrance,
          );
        }
      } else {
        res = await _renderEncodedFallback(
          requestGen,
          bytes,
          panel,
          effectiveVibrance,
        );
      }

      sw.stop();
      if (_disposed || res.generation != _generation) return;
      _acceptRenderOutput(
        width: res.width,
        height: res.height,
        generation: res.generation,
        previewRgba: res.previewRgba,
        sourceRgba: res.sourceRgba,
        sourceHandle: res.sourceHandle,
        handleKey: currentKey,
        elapsedMs: sw.elapsedMilliseconds,
        paletteId: res.paletteId,
        paletteMeasured: res.paletteId.contains('measured') ||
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
    double effectiveVibrance,
  ) {
    return _renderEncoded(
      frb.EncodedPreviewRequest(
        generation: requestGen,
        width: panel.width,
        height: panel.height,
        bytes: bytes,
        colorSchemeWire: panel.colorSchemeWire,
        paletteName: null,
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
        refineDithering: _refineDithering,
        dbsMaxPasses: _refineDithering ? _dbsPasses : 0,
      ),
    );
  }

  void _acceptRenderOutput({
    required int width,
    required int height,
    required BigInt generation,
    required Uint8List previewRgba,
    required Uint8List? sourceRgba,
    required BigInt? sourceHandle,
    required (int, int, int, String) handleKey,
    required int elapsedMs,
    required String paletteId,
    required bool paletteMeasured,
    required String fingerprintHex,
  }) {
    if (sourceHandle != null && !hasCustomGeometry) {
      _sourceHandle = sourceHandle;
      _sourceHandleKey = handleKey;
    }
    _elapsedMs = elapsedMs;
    _paletteId = paletteId;
    _paletteMeasured = paletteMeasured;
    _fingerprintHex = fingerprintHex;
    _latestPreviewRgba = previewRgba;
    _latestPreviewWidth = width;
    _latestPreviewHeight = height;
    _isRendering = false;
    _renderError = null;

    _previewSlot.update(
      pixels: previewRgba,
      width: width,
      height: height,
      generation: generation,
      currentSourceGeneration: () => _generation,
    );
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

  Future<bool> _sendImpl() async {
    if (_disposed || !hasPhoto || isSending) return false;
    final deviceKey = _selectedPanel.deviceKey;
    if (deviceKey == null) {
      _sendError = 'Select a discovered display before sending.';
      _safeNotify();
      return false;
    }
    _isSending = true;
    _sendError = null;
    _sendStatusMessage = 'Sending to ${_selectedPanel.name}…';
    _safeNotify();

    try {
      final isLab = isLabMethodSelected;
      final effectiveVibrance = _selectedPanel.isMonochrome ? 0.0 : _vibrance;
      final report = await _ble.sendTestPattern(
        deviceKeyOverride: deviceKey,
        refreshMode: 'full',
        algorithm: isLab ? 'atkinson' : _ditherMethodId,
        colorSchemeWire: _selectedPanel.colorSchemeWire,
        encodedImage: _encodedBytes,
        rotationDeg: _rotationDeg,
        fitMode: _fitMode,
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
        labMethod: isLab ? _ditherMethodId : null,
        labParams: isLab
            ? frb_lab.DitherLabParams(
                gamma: _gamma,
                vibrance: effectiveVibrance,
                sharpen: _sharpen,
                contrast: _contrast,
                autoContrast: _autoContrast,
                edgeWeight: 0.0,
                dbsPasses: _refineDithering ? _dbsPasses : 0,
                mattePx: _mattePx,
              )
            : null,
      );
      if (_disposed) return false;
      _lastSendReport = report;
      final ok = report != null && report.outcome == 'completed';
      if (ok) {
        _sendStatusMessage = 'Sent to ${_selectedPanel.name}';
        await onSendCompleted?.call(
          deviceKey: deviceKey,
          width: _latestPreviewWidth > 0
              ? _latestPreviewWidth
              : _selectedPanel.width,
          height: _latestPreviewHeight > 0
              ? _latestPreviewHeight
              : _selectedPanel.height,
          colorSchemeWire: _selectedPanel.colorSchemeWire,
          algorithm: _ditherMethodId,
          paletteId: _paletteId ?? _selectedPanel.schemeLabel,
          fingerprintHex: _fingerprintHex ?? '',
          previewRgba: _latestPreviewRgba,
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
}
