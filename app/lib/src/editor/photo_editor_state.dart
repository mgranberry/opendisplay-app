part of 'photo_editor_controller.dart';

sealed class _EditorLifecycle {
  const _EditorLifecycle();
}

final class _EditorUninitialized extends _EditorLifecycle {
  const _EditorUninitialized();
}

final class _EditorReady extends _EditorLifecycle {
  const _EditorReady();
}

final class _EditorDisposed extends _EditorLifecycle {
  const _EditorDisposed({required this.wasInitialized});
  final bool wasInitialized;
}

sealed class _ThumbsPhase {
  const _ThumbsPhase();
}

final class _ThumbsIdle extends _ThumbsPhase {
  const _ThumbsIdle();
}

final class _ThumbsPending extends _ThumbsPhase {
  const _ThumbsPending();
}

final class _ThumbsInFlight extends _ThumbsPhase {
  const _ThumbsInFlight({required this.hasPending});
  final bool hasPending;
}

sealed class _RenderPhase {
  const _RenderPhase();
}

final class _RenderIdle extends _RenderPhase {
  const _RenderIdle();
}

final class _RenderScheduled extends _RenderPhase {
  const _RenderScheduled({required this.refinePass});
  final bool refinePass;
}

final class _RenderInFlight extends _RenderPhase {
  const _RenderInFlight();
}

final class _RenderInFlightWithPending extends _RenderPhase {
  const _RenderInFlightWithPending({required this.pendingRefinePass});
  final bool pendingRefinePass;
}

Future<List<frb.StudioTonePresetInfo>> _defaultListTonePresets() async {
  await ensureRustLibInitialized();
  return frb.listTonePresets();
}

Future<frb.PreviewResponse> _defaultRenderEncoded(
  frb.EncodedPreviewRequest req,
) async {
  await ensureRustLibInitialized();
  return frb.renderPreviewEncoded(req: req);
}

Future<frb.PreviewResponse> _defaultRenderRgba(frb.PreviewRequest req) async {
  await ensureRustLibInitialized();
  return frb.renderPreviewRgba(req: req);
}

Future<frb.PreviewResponse> _defaultRenderSmartCropEncoded(
  frb.SmartCropEncodedPreviewRequest req,
) async {
  await ensureRustLibInitialized();
  return frb.smartCropRenderEncoded(req: req);
}

Future<void> _defaultSavePreset({
  required String ditherMethodId,
  required int dbsPasses,
  required String tonePresetId,
  required String fitMode,
}) async {
  await ensureRustLibInitialized();
  final current = await frb.getAppPrefs();
  await frb.setAppPrefs(
    prefs: frb_prefs.StudioAppPrefs(
      temperatureUnit: current.temperatureUnit,
      clockFormat: current.clockFormat,
      defaultDitherMethod: ditherMethodId,
      defaultDbsPasses: dbsPasses,
      defaultTonePreset: tonePresetId,
      defaultFitMode: fitMode,
      showTelemetryCharts: current.showTelemetryCharts,
    ),
  );
}

void _defaultRgbaDecode(
  Uint8List pixels,
  int width,
  int height,
  void Function(ui.Image image) onDecoded,
) => ui.decodeImageFromPixels(
  pixels,
  width,
  height,
  ui.PixelFormat.rgba8888,
  onDecoded,
);

extension _PhotoEditorLifecycleOps on PhotoEditorController {
  Future<void> _initializeImpl() async {
    if (_disposed || _initialized) return;
    try {
      final loaded = await _listTonePresets();
      if (_disposed) return;
      _presets = List.unmodifiable(loaded);
      if (_activePresetId != null) {
        final match = _presets
            .where((p) => p.id == _activePresetId)
            .firstOrNull;
        if (match != null) _applyPresetFields(match);
      }
    } catch (err) {
      if (_disposed) return;
      _renderError =
          'Failed to load presets: ${formatStudioError(err, context: 'editor.presets')}';
    }
    _lifecycle = const _EditorReady();
    _syncPanels(triggerRender: false);

    final existing = _intake.selectedBytes;
    if (existing != null && existing.isNotEmpty && _encodedBytes == null) {
      await setEncodedPhoto(existing);
    } else {
      _safeNotify();
    }
  }

  void _syncPanels({required bool triggerRender}) {
    final built = <EditorPanelTarget>[];
    for (final tag in _ble.visibleTags) {
      final cfg = _ble.cachedConfigFor(tag.deviceKey);
      final isLan = _ble.isLanReachable(tag.deviceKey);
      final isBle = _ble.isHeard(tag.deviceKey);
      final batteryPct = estimateBatteryPercent(
        batteryMv: tag.batteryMv,
        capacityEstimatorWire: cfg?.capacityEstimatorWire,
        powerModeWire: cfg?.powerModeWire,
      );
      built.add(
        EditorPanelTarget(
          id: tag.deviceKey,
          deviceKey: tag.deviceKey,
          name: cfg?.friendlyName ?? tag.localName ?? tag.deviceKey,
          width: (cfg != null && cfg.panelWidth > 0) ? cfg.panelWidth : 800,
          height: (cfg != null && cfg.panelHeight > 0) ? cfg.panelHeight : 480,
          colorSchemeWire: cfg?.colorSchemeWire ?? 4,
          connected: isBle || isLan,
          batteryPercent: batteryPct,
          routeLabel: isLan ? 'LAN' : 'BLE',
          driveModes: cfg?.driveModes ?? const [],
        ),
      );
    }
    built.addAll(kOfflineReferencePanels);

    final currentId = _selectedPanel.id;
    final preferredKey =
        _selectedPanel.deviceKey ??
        _initialDeviceKey ??
        _ble.selectedTag?.deviceKey;
    EditorPanelTarget? nextSelected;
    if (preferredKey != null) {
      nextSelected = built
          .where((p) => p.deviceKey == preferredKey)
          .firstOrNull;
    }
    nextSelected ??= built.where((p) => p.id == currentId).firstOrNull;
    nextSelected ??= built.first;

    final dimsChanged =
        _selectedPanel.width != nextSelected.width ||
        _selectedPanel.height != nextSelected.height;
    final prevEffectiveScheme = effectiveColorSchemeWire;
    final panelChanged = _selectedPanel.id != nextSelected.id;
    _panels = List.unmodifiable(built);
    _selectedPanel = nextSelected;
    if (panelChanged ||
        (_selectedDriveMode != null && activeDriveMode == null)) {
      _selectedDriveMode = null;
    }
    final schemeChanged = prevEffectiveScheme != effectiveColorSchemeWire;
    if (dimsChanged) _invalidateSourceHandle();
    if (triggerRender && (dimsChanged || schemeChanged) && hasPhoto) {
      unawaited(_scheduleRender(immediate: true));
    } else {
      _safeNotify();
    }
  }
}
