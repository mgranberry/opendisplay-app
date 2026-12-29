part of 'photo_editor_controller.dart';

extension _PhotoEditorMutations on PhotoEditorController {
  void _setDesktopLayoutActiveImpl(bool active) {
    if (_disposed || _desktopLayoutActive == active) return;
    _desktopLayoutActive = active;
    if (!active) {
      _setThumbsPending(false);
      final drain = _thumbDrainCompleter;
      _thumbDrainCompleter = null;
      if (drain != null && !drain.isCompleted) {
        drain.complete();
      }
      return;
    }
    if (_enableAlgorithmThumbnails &&
        hasPhoto &&
        !_thumbsInFlight &&
        _latestThumbRgba.isEmpty) {
      _thumbGeneration = _thumbGeneration + BigInt.one;
      _setThumbsPending(true);
      _thumbDrainCompleter ??= Completer<void>();
      unawaited(_pumpThumbnailRenders());
    }
  }

  void _setMobileStepImpl(PhotoEditorMobileStep step) {
    if (_disposed || _mobileStep == step) return;
    _mobileStep = step;
    if (step == PhotoEditorMobileStep.epaperFilter &&
        _debounce > Duration.zero &&
        hasPhoto &&
        _refineDithering &&
        _dbsPasses > 0 &&
        _renderPhase is _RenderIdle) {
      final gen = _generation;
      _refineTimer?.cancel();
      _refineTimer = Timer(const Duration(milliseconds: 180), () {
        if (!_disposed && gen == _generation && !_pendingRender) {
          _queuePendingRender(refinePass: true);
          unawaited(_pumpRenderLoop());
        }
      });
    }
    _safeNotify();
  }

  Future<void> _selectPanelImpl(String panelId) async {
    if (_disposed) return;
    final next = _panels.where((p) => p.id == panelId).firstOrNull;
    if (next == null || next.id == _selectedPanel.id) return;
    final dimsChanged =
        _selectedPanel.width != next.width ||
        _selectedPanel.height != next.height;
    _selectedPanel = next;
    _selectedDriveMode = null;
    _colorSchemeOverride = null;
    _sendError = null;
    if (next.deviceKey != null) {
      final tag = _ble.visibleTags
          .where((t) => t.deviceKey == next.deviceKey)
          .firstOrNull;
      if (tag != null) _ble.selectTag(tag);
    }
    if (dimsChanged) _invalidateSourceHandle();
    if (hasPhoto) {
      await _scheduleRender(immediate: true);
    } else {
      _safeNotify();
    }
  }

  Future<void> _selectDriveModeImpl(int? modeIndex) async {
    if (_disposed || _selectedDriveMode == modeIndex) return;
    if (modeIndex != null) {
      final supported = _selectedPanel.driveModes.any(
        (m) => m.modeIndex == modeIndex && m.supported,
      );
      if (!supported) return;
    }
    _selectedDriveMode = modeIndex;
    _colorSchemeOverride = null;
    if (hasPhoto) {
      await _scheduleRender(immediate: true);
    } else {
      _safeNotify();
    }
  }

  Future<void> _setEncodedPhotoImpl(Uint8List bytes) async {
    if (_disposed || bytes.isEmpty) return;
    _encodedBytes = bytes;
    _invalidateSourceHandle();
    _sendError = null;
    _sendStatusMessage = null;
    _savedPresetMessage = null;
    await _scheduleRender(immediate: true);
  }

  void _applyPresetFields(frb.StudioTonePresetInfo p) {
    _exposure = p.exposure;
    _contrast = p.contrast;
    _autoContrast = p.autoContrast;
    _saturation = p.saturation;
    _gamma = p.gamma;
    _shadowBoost = p.shadowBoost;
    _highlightCompress = p.highlightCompress;
    _vibrance = p.vibrance;
    _sharpen = p.sharpen;
    _mattePx = p.mattePx;
  }

  Future<void> _setToneImpl({
    bool? autoContrast,
    double? shadowBoost,
    double? highlightCompress,
    double? gamma,
    double? contrast,
    double? exposure,
    double? sharpen,
    double? vibrance,
    double? saturation,
    bool immediate = false,
  }) async {
    if (_disposed) return;
    _activePresetId = null;
    final manualToneTouched =
        contrast != null ||
        exposure != null ||
        gamma != null ||
        shadowBoost != null ||
        highlightCompress != null;
    if (autoContrast != null) {
      _autoContrast = autoContrast;
    } else if (manualToneTouched) {
      // Disengage auto-contrast as soon as the user drags a manual tone slider
      // so histogram re-stretching never fights manual Brightness/Contrast/Gamma.
      _autoContrast = false;
    }
    if (shadowBoost != null) _shadowBoost = shadowBoost;
    if (highlightCompress != null) _highlightCompress = highlightCompress;
    if (gamma != null) _gamma = gamma;
    if (contrast != null) _contrast = contrast;
    if (exposure != null) _exposure = exposure;
    if (sharpen != null) _sharpen = sharpen;
    if (vibrance != null) _vibrance = vibrance;
    if (saturation != null) _saturation = saturation;
    await _scheduleRender(immediate: immediate);
  }

  Future<void> _setGeometryImpl({
    String? fitMode,
    int? rotationDeg,
    double? userRotationDeg,
    bool? flipHorizontal,
    bool? flipVertical,
    bool? saliencyFraming,
    String? aspectPreset,
    SmartCropRect? manualCropRect,
    bool clearManualCrop = false,
    bool immediate = true,
  }) async {
    if (_disposed) return;
    if (fitMode != null) _fitMode = fitMode;
    if (rotationDeg != null) {
      final norm = rotationDeg % 360;
      _rotationDeg = norm < 0 ? norm + 360 : norm;
    }
    if (userRotationDeg != null) {
      _userRotationDeg = userRotationDeg.clamp(-180.0, 180.0);
    }
    if (flipHorizontal != null) _flipHorizontal = flipHorizontal;
    if (flipVertical != null) _flipVertical = flipVertical;
    if (saliencyFraming != null) {
      _saliencyFraming = saliencyFraming;
      if (saliencyFraming) _manualCropRect = null;
    }
    if (aspectPreset != null) _aspectPreset = aspectPreset;
    if (clearManualCrop) {
      _manualCropRect = null;
    } else if (manualCropRect != null) {
      _manualCropRect = manualCropRect;
    }
    _invalidateSourceHandle();
    await _scheduleRender(
      immediate: immediate,
      debounceOverride: !immediate && _debounce > Duration.zero
          ? (_debounce > const Duration(milliseconds: 140)
                ? _debounce
                : const Duration(milliseconds: 140))
          : null,
    );
  }

  Future<bool> _savePresetImpl() async {
    if (_disposed) return false;
    try {
      final presetId = _activePresetId ?? 'auto';
      final passes = _refineDithering ? _dbsPasses : 0;
      await _savePresetFn(
        ditherMethodId: _ditherMethodId,
        dbsPasses: passes,
        tonePresetId: presetId,
        fitMode: _fitMode,
      );
      if (_disposed) return false;
      _savedPresetMessage =
          "Saved default preset (${friendlyDitherMethodLabel(_ditherMethodId)})";
      _safeNotify();
      return true;
    } catch (err) {
      if (!_disposed) {
        _sendError =
            'Failed to save preset: ${formatStudioError(err, context: 'editor.savePreset')}';
        _safeNotify();
      }
      return false;
    }
  }

  Future<void> _scheduleRender({
    required bool immediate,
    bool refreshThumbnails = true,
    Duration? debounceOverride,
  }) async {
    if (_disposed) return;
    _cancelRenderTimers();
    if (!hasPhoto) {
      _clearPendingRender();
      _safeNotify();
      return;
    }
    _generation = _generation + BigInt.one;
    if (refreshThumbnails &&
        _enableAlgorithmThumbnails &&
        _desktopLayoutActive) {
      _thumbGeneration = _thumbGeneration + BigInt.one;
      _setThumbsPending(true);
      _thumbDrainCompleter ??= Completer<void>();
    }
    _isRendering = true;
    _renderError = null;
    // Latest-wins single-slot coalescing: never queue more than 1 pending
    // render behind at most 1 in-flight Rust render.
    _queuePendingRender(refinePass: false);
    _safeNotify();

    final drain = _renderDrainCompleter ??= Completer<void>();
    if (_renderInFlight) {
      return drain.future;
    }
    final effectiveDebounce = debounceOverride ?? _debounce;
    if (!immediate && effectiveDebounce > Duration.zero) {
      _debounceTimer = Timer(
        effectiveDebounce,
        () => unawaited(_pumpRenderLoop()),
      );
      return drain.future;
    }
    await _pumpRenderLoop();
  }

  Future<void> _pumpRenderLoop() async {
    if (_disposed || _renderInFlight || !_pendingRender) return;
    try {
      while (!_disposed && _pendingRender) {
        final gen = _generation;
        final refinePass = _pendingRefinePass;
        _renderPhase = const _RenderInFlight();
        await _dispatchRender(gen, refinePass: refinePass);
        if (_disposed) break;
        final onMobileStep1 =
            !_desktopLayoutActive &&
            _mobileStep == PhotoEditorMobileStep.selectAndRotate;
        final wantsRefine =
            !onMobileStep1 &&
            !_pendingRender &&
            !refinePass &&
            gen == _generation &&
            _refineDithering &&
            _dbsPasses > 0;
        if (wantsRefine) {
          if (_debounce == Duration.zero) {
            _queuePendingRender(refinePass: true);
          } else {
            _refineTimer = Timer(const Duration(milliseconds: 180), () {
              if (!_disposed && gen == _generation && !_pendingRender) {
                _queuePendingRender(refinePass: true);
                unawaited(_pumpRenderLoop());
              }
            });
          }
        }
      }
      if (!_disposed &&
          _thumbsPending &&
          _enableAlgorithmThumbnails &&
          _desktopLayoutActive) {
        unawaited(_pumpThumbnailRenders());
      }
    } finally {
      _renderPhase = switch (_renderPhase) {
        _RenderInFlightWithPending(:final pendingRefinePass) =>
          _RenderScheduled(refinePass: pendingRefinePass),
        _RenderInFlight() => const _RenderIdle(),
        final other => other,
      };
      final drain = _renderDrainCompleter;
      if (!_pendingRender && drain != null) {
        _renderDrainCompleter = null;
        if (!drain.isCompleted) drain.complete();
      }
    }
  }
}
