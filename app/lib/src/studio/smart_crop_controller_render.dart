part of 'smart_crop_controller.dart';

/// Explicit Dart 3 sealed FSM for single-slot latest-wins render coalescing.
sealed class _CropRenderPhase {
  const _CropRenderPhase();
}

final class _CropRenderIdle extends _CropRenderPhase {
  const _CropRenderIdle();
}

final class _CropRenderInFlight extends _CropRenderPhase {
  const _CropRenderInFlight({required this.generation});

  final int generation;
}

final class _CropRenderInFlightWithPending extends _CropRenderPhase {
  const _CropRenderInFlightWithPending({required this.generation});

  final int generation;
}

extension _SmartCropControllerRender on SmartCropController {
  Future<bool> _rebuildOrientedSource({required bool recomputeCrop}) async {
    final source = _editingRgba;
    if (source == null || _editingWidth <= 0 || _editingHeight <= 0) {
      return false;
    }

    final orientedGen = ++_orientedGeneration;
    final appliedRotationDeg = _transform.rotationDeg;
    final oriented = await _cropBridge.prepareOrientedSourceWithHandle(
      srcWidth: _editingWidth,
      srcHeight: _editingHeight,
      srcRgba: source,
      exifOrientation: _exifOrientation,
      deviceRotationDeg: _device.deviceRotationDeg,
      flipHorizontal: _transform.flipHorizontal,
      flipVertical: _transform.flipVertical,
      userRotationDeg: appliedRotationDeg,
    );
    if (_disposed || orientedGen != _orientedGeneration) return false;
    _orientedWidth = oriented.width;
    _orientedHeight = oriented.height;
    _orientedRgba = oriented.rgba;
    _orientedSourceHandle = oriented.sourceHandle;
    _orientedRotationDeg = appliedRotationDeg;

    if (!recomputeCrop &&
        _transform.isManualCrop &&
        effectiveAspectRatio != null) {
      _transform = _transform.copyWith(
        cropRect: refitCropRectToAspect(
          current: _transform.cropRect,
          srcWidth: _orientedWidth,
          srcHeight: _orientedHeight,
          targetAspectRatio: effectiveAspectRatio!,
        ),
      );
    }

    _orientedSourceSlot.update(
      pixels: oriented.rgba,
      width: oriented.width,
      height: oriented.height,
      generation: BigInt.from(orientedGen),
      currentSourceGeneration: () => BigInt.from(_orientedGeneration),
    );
    _safeNotify();

    if (recomputeCrop) {
      return _recomputeAutoCropRect();
    }
    return true;
  }

  Future<bool> _recomputeAutoCropRect() async {
    final oriented = _orientedRgba;
    if (oriented == null || _orientedWidth <= 0 || _orientedHeight <= 0) {
      return false;
    }
    final cropGen = ++_autoCropGeneration;
    final orientedGen = _orientedGeneration;
    if (_transform.fitMode != SmartCropFitMode.cover) {
      _transform = _transform.copyWith(cropRect: SmartCropRect.full);
      return true;
    }
    final ratio =
        effectiveAspectRatio ??
        (_device.panelWidth / math.max(1, _device.panelHeight));
    if (_transform.saliencyEnabled) {
      final handle = _orientedSourceHandle;
      final saliency = handle != null
          ? await _cropBridge.analyzeSaliencyByHandle(
              sourceHandle: handle,
              width: _orientedWidth,
              height: _orientedHeight,
              fallbackRgba: oriented,
              targetAspectRatio: ratio,
            )
          : await _cropBridge.analyzeSaliency(
              width: _orientedWidth,
              height: _orientedHeight,
              rgba: oriented,
              targetAspectRatio: ratio,
            );
      if (_disposed ||
          cropGen != _autoCropGeneration ||
          orientedGen != _orientedGeneration) {
        return false;
      }
      _latestSaliency = saliency;
      _transform = _transform.copyWith(cropRect: saliency.suggestedCrop);
    } else {
      final coverRect = _cropBridge.coverCropRect(
        srcWidth: _orientedWidth,
        srcHeight: _orientedHeight,
        targetRatio: ratio,
      );
      _transform = _transform.copyWith(cropRect: coverRect);
    }
    return true;
  }

  Future<void> _renderExactPanelPreview() async {
    if (_disposed || _orientedRgba == null) return;

    // Increment generation synchronously BEFORE any await or coalesce decision
    // so an in-flight render immediately recognizes it has been superseded.
    final requestedGen = ++_generation;

    switch (_renderPhase) {
      case _CropRenderInFlight(generation: final activeGen):
      case _CropRenderInFlightWithPending(generation: final activeGen):
        _renderPhase = _CropRenderInFlightWithPending(generation: activeGen);
        await _renderDrainCompleter?.future;
        return;
      case _CropRenderIdle():
        break;
    }

    final drainCompleter = Completer<void>();
    _renderDrainCompleter = drainCompleter;
    var activeGen = requestedGen;

    try {
      while (!_disposed) {
        final oriented = _orientedRgba;
        if (oriented == null) break;

        _renderPhase = _CropRenderInFlight(generation: activeGen);
        final gen = activeGen;
        final targetW = _device.panelWidth;
        final targetH = _device.panelHeight;
        final deviceId = _device.deviceId;
        final schemeWire = _device.colorSchemeWire;
        final paletteName = _device.paletteName;

        _previewBusy = true;
        _previewError = null;
        _safeNotify();

        try {
          final croppedRgba = await _cropBridge.cropAndResizeToExactPanel(
            srcWidth: _orientedWidth,
            srcHeight: _orientedHeight,
            srcRgba: oriented,
            targetWidth: targetW,
            targetHeight: targetH,
            cropRect: _transform.cropRect,
            fitMode: _transform.fitMode,
            aspectPreset: _transform.aspectPreset,
          );
          if (_disposed) break;
          if (gen != _generation ||
              _renderPhase is _CropRenderInFlightWithPending) {
            activeGen = ++_generation;
            continue;
          }

          final resp = await _renderRgba(
            frb.PreviewRequest(
              generation: BigInt.from(gen),
              width: targetW,
              height: targetH,
              rgba: croppedRgba,
              colorSchemeWire: schemeWire,
              paletteName: paletteName,
              algorithm: _algorithm,
              exposure: _exposure,
              contrast: _contrast,
              autoContrast: _autoContrast,
              saturation: _saturation,
              toneMapKnee: _toneMapKnee,
              refineDithering: false,
            ),
          );
          if (_disposed) break;
          if (gen != _generation ||
              _renderPhase is _CropRenderInFlightWithPending) {
            activeGen = ++_generation;
            continue;
          }

          _renderedFrame = SmartCropRenderedFrame(
            generation: gen,
            deviceId: deviceId,
            width: resp.width,
            height: resp.height,
            colorSchemeWire: schemeWire,
            croppedRgba: croppedRgba,
            previewRgba: resp.previewRgba,
            canonicalPixels: resp.canonicalPixels,
            fingerprintHex: resp.fingerprintHex,
          );
          _renderedFrameIsFullRes = !_isProxyDownscaled;
          _previewSlot.update(
            pixels: resp.previewRgba,
            width: resp.width,
            height: resp.height,
            generation: BigInt.from(gen),
            currentSourceGeneration: () => BigInt.from(_generation),
          );
          _previewBusy = false;
          _previewError = null;
          _safeNotify();
        } catch (err) {
          if (_disposed) break;
          if (gen != _generation ||
              _renderPhase is _CropRenderInFlightWithPending) {
            activeGen = ++_generation;
            continue;
          }
          _previewBusy = false;
          _previewError = formatStudioError(err, context: 'smartCrop.preview');
          _safeNotify();
        }

        if (_renderPhase is _CropRenderInFlightWithPending && !_disposed) {
          activeGen = ++_generation;
          continue;
        }
        break;
      }
    } finally {
      final wasBusy = _previewBusy;
      _previewBusy = false;
      _renderPhase = const _CropRenderIdle();
      if (identical(_renderDrainCompleter, drainCompleter)) {
        _renderDrainCompleter = null;
      }
      if (!drainCompleter.isCompleted) {
        drainCompleter.complete();
      }
      if (wasBusy) {
        _safeNotify();
      }
    }
  }

  /// Single full-resolution export pass run on [flickSend] when interactive
  /// editing used a downscaled proxy, ensuring tight crops upload crisp pixels.
  Future<void> _renderFullResExportFrame() async {
    final raw = _rawRgba;
    if (_disposed || raw == null || _rawWidth <= 0 || _rawHeight <= 0) return;
    final gen = ++_generation;
    final targetW = _device.panelWidth;
    final targetH = _device.panelHeight;
    final deviceId = _device.deviceId;
    final schemeWire = _device.colorSchemeWire;
    final paletteName = _device.paletteName;

    _previewBusy = true;
    _previewError = null;
    _safeNotify();

    try {
      final oriented = await _cropBridge.prepareOrientedSource(
        srcWidth: _rawWidth,
        srcHeight: _rawHeight,
        srcRgba: raw,
        exifOrientation: _exifOrientation,
        deviceRotationDeg: _device.deviceRotationDeg,
        flipHorizontal: _transform.flipHorizontal,
        flipVertical: _transform.flipVertical,
        userRotationDeg: _transform.rotationDeg,
      );
      if (_disposed || gen != _generation) return;

      final croppedRgba = await _cropBridge.cropAndResizeToExactPanel(
        srcWidth: oriented.width,
        srcHeight: oriented.height,
        srcRgba: oriented.rgba,
        targetWidth: targetW,
        targetHeight: targetH,
        cropRect: _transform.cropRect,
        fitMode: _transform.fitMode,
        aspectPreset: _transform.aspectPreset,
      );
      if (_disposed || gen != _generation) return;

      final resp = await _renderRgba(
        frb.PreviewRequest(
          generation: BigInt.from(gen),
          width: targetW,
          height: targetH,
          rgba: croppedRgba,
          colorSchemeWire: schemeWire,
          paletteName: paletteName,
          algorithm: _algorithm,
          exposure: _exposure,
          contrast: _contrast,
          autoContrast: _autoContrast,
          saturation: _saturation,
          toneMapKnee: _toneMapKnee,
          refineDithering: false,
        ),
      );
      if (_disposed || gen != _generation) return;

      _renderedFrame = SmartCropRenderedFrame(
        generation: gen,
        deviceId: deviceId,
        width: resp.width,
        height: resp.height,
        colorSchemeWire: schemeWire,
        croppedRgba: croppedRgba,
        previewRgba: resp.previewRgba,
        canonicalPixels: resp.canonicalPixels,
        fingerprintHex: resp.fingerprintHex,
      );
      _renderedFrameIsFullRes = true;
      _previewSlot.update(
        pixels: resp.previewRgba,
        width: resp.width,
        height: resp.height,
        generation: BigInt.from(gen),
        currentSourceGeneration: () => BigInt.from(_generation),
      );
      _previewError = null;
    } catch (err) {
      if (_disposed || gen != _generation) return;
      _previewError = formatStudioError(err, context: 'smartCrop.preview');
    } finally {
      _previewBusy = false;
      _safeNotify();
    }
  }

  Future<SmartCropUploadOutcome?> _executeFlickSend({
    required String refreshIntent,
  }) async {
    if (_disposed || _sending) return null;
    if (!hasSource) {
      _failSend('No photo selected to send.');
      return null;
    }

    if (_draftRotationDeg != null) {
      await commitDraftRotationDeg();
    }
    // Always drain any in-flight interactive proxy render before exporting so
    // it cannot race against _renderFullResExportFrame or overwrite _generation.
    if (_renderPhase is! _CropRenderIdle) {
      await _renderDrainCompleter?.future;
      if (_disposed) return null;
    }

    final frameStale =
        _previewError != null ||
        _renderedFrame == null ||
        _renderedFrame!.generation != _generation ||
        _renderedFrame!.deviceId != _device.deviceId ||
        _renderedFrame!.width != _device.panelWidth ||
        _renderedFrame!.height != _device.panelHeight;

    if (_isProxyDownscaled) {
      if (frameStale || !_renderedFrameIsFullRes) {
        await _renderFullResExportFrame();
      }
    } else if (frameStale) {
      await _renderExactPanelPreview();
    }

    if (_disposed) return null;
    final frame = _renderedFrame;
    if (_previewError != null ||
        frame == null ||
        frame.generation != _generation ||
        (_isProxyDownscaled && !_renderedFrameIsFullRes)) {
      _failSend(_previewError ?? 'Preview frame not ready.');
      return null;
    }
    final handler = onSend;
    if (handler == null) {
      _failSend('Upload queue is not connected.');
      return null;
    }

    final preferPipe = _device.supportsPipe;
    final preflightDowngrade = preferPipe
        ? null
        : 'Panel does not support Pipe; downgraded to standard upload queue.';

    _sending = true;
    _sendError = null;
    _lastOutcome = null;
    _transferProgress = SmartCropTransferProgress(
      stage: SmartCropTransferStage.queued,
      fraction: 0.0,
      message: preferPipe
          ? 'Queued for Pipe transfer…'
          : 'Queued for standard transfer…',
      downgradedNotice: preflightDowngrade,
    );
    _safeNotify();

    final payload = SmartCropUploadPayload(
      device: _device,
      frame: frame,
      preferPipe: preferPipe,
      refreshIntent: refreshIntent,
      downgradeReason: preflightDowngrade,
    );

    try {
      final outcome = await handler(payload, (progress) {
        if (_disposed) return;
        _transferProgress = SmartCropTransferProgress(
          stage: progress.stage,
          fraction: progress.fraction.clamp(0.0, 1.0),
          message: progress.message,
          downgradedNotice: progress.downgradedNotice ?? preflightDowngrade,
        );
        _safeNotify();
      });
      if (_disposed) return null;
      final notice = outcome.downgradedNotice ?? preflightDowngrade;
      _lastOutcome = SmartCropUploadOutcome(
        usedPipe: outcome.usedPipe,
        downgradedNotice: notice,
        summaryMessage: outcome.summaryMessage,
      );
      _transferProgress = SmartCropTransferProgress(
        stage: SmartCropTransferStage.completed,
        fraction: 1.0,
        message:
            outcome.summaryMessage ??
            (outcome.usedPipe
                ? 'Sent via Pipe (${frame.width}×${frame.height})'
                : 'Sent via standard transfer (${frame.width}×${frame.height})'),
        downgradedNotice: notice,
      );
      return _lastOutcome;
    } catch (err) {
      if (_disposed) return null;
      _sendError = formatStudioError(err, context: 'smartCrop.send');
      _transferProgress = SmartCropTransferProgress(
        stage: SmartCropTransferStage.error,
        fraction: 0.0,
        message: _sendError,
        downgradedNotice: preflightDowngrade,
      );
      return null;
    } finally {
      _sending = false;
      _safeNotify();
    }
  }

  void _failSend(String message) {
    _sendError = message;
    _transferProgress = SmartCropTransferProgress(
      stage: SmartCropTransferStage.error,
      fraction: 0.0,
      message: message,
    );
    _safeNotify();
  }
}
