// ignore_for_file: prefer_initializing_formals
import 'dart:async';
import 'dart:ui' as ui;

import 'package:flutter/foundation.dart';

import '../battery/battery_soc.dart';
import '../ble/universal_ble_adapter.dart';
import '../bridge/studio_bridge.dart';
import '../gallery/gallery_settings.dart';
import '../intake/image_intake.dart';
import '../rust/api.dart' as frb;
import '../rust/ble.dart' as frb_ble;
import '../rust/prefs.dart' as frb_prefs;
import '../shell/preview_image_cache.dart';
import '../studio/smart_crop_models.dart' show SmartCropRect;
import 'photo_editor_models.dart';
import 'preview_surface_client.dart';

export 'photo_editor_models.dart';

part 'photo_editor_mutations.dart';
part 'photo_editor_render.dart';
part 'photo_editor_send.dart';

/// Single authoritative controller for the unified Photo Studio & Editor (`OD-130`).
///
/// Serves both the `< 768 px` mobile 2-step flow (`Select & Rotate` ->
/// `E-Paper Filter`) and the `>= 768 px` desktop 3-column workbench without
/// duplicating state, timers, or BLE sessions. Zero Dart image math: all tone
/// curves, OKLab mapping, cropping, rotation, saliency framing, dithering, and
/// live mini-dithered algorithm explorer thumbnails execute inside Rust via FRB.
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

class PhotoEditorController extends ChangeNotifier {
  PhotoEditorController({
    required BleBridgeController ble,
    required ImageIntakeController intake,
    String? initialDeviceKey,
    frb_prefs.StudioAppPrefs? initialPrefs,
    PhotoEditorMobileStep initialMobileStep =
        PhotoEditorMobileStep.selectAndRotate,
    this.onSendCompleted,
    ListTonePresetsFn? listTonePresets,
    RenderEncodedFn? renderEncoded,
    RenderRgbaFn? renderRgba,
    RenderSmartCropEncodedFn? renderSmartCropEncoded,
    SaveEditorPresetFn? savePresetFn,
    RgbaPreviewDecoder? imageDecoder,
    Duration debounce = const Duration(milliseconds: 50),
    bool enableAlgorithmThumbnails = true,
    bool useNativePreviewSurface = false,
  }) : _ble = ble,
       _intake = intake,
       _initialDeviceKey = initialDeviceKey,
       _mobileStep = initialMobileStep,
       _listTonePresets = listTonePresets ?? _defaultListTonePresets,
       _renderEncoded = renderEncoded ?? _defaultRenderEncoded,
       _renderRgba = renderRgba ?? _defaultRenderRgba,
       _renderSmartCropEncoded =
           renderSmartCropEncoded ?? _defaultRenderSmartCropEncoded,
       _savePresetFn = savePresetFn ?? _defaultSavePreset,
       _debounce = debounce,
       _enableAlgorithmThumbnails = enableAlgorithmThumbnails,
       _useNativePreviewSurface = useNativePreviewSurface {
    final decoder = imageDecoder ?? _defaultRgbaDecode;
    _previewSlot = PreviewImageSlot(onUpdated: _safeNotify, decoder: decoder);
    _sourceSlot = PreviewImageSlot(onUpdated: _safeNotify, decoder: decoder);
    _thumbSlots = {
      for (final card in kDesktopAlgorithmCards)
        card.id: PreviewImageSlot(onUpdated: _safeNotify, decoder: decoder),
    };
    if (initialPrefs != null) {
      _ditherMethodId = initialPrefs.defaultDitherMethod.isNotEmpty
          ? initialPrefs.defaultDitherMethod
          : 'atkinson';
      _dbsPasses = initialPrefs.defaultDbsPasses.clamp(0, 20);
      _refineDithering = _dbsPasses > 0;
      _fitMode = initialPrefs.defaultFitMode.isNotEmpty
          ? initialPrefs.defaultFitMode
          : 'cover';
      _activePresetId = initialPrefs.defaultTonePreset;
    }
    _ble.addListener(_onBleChanged);
    _intake.addListener(_onIntakeItemsChanged);
    _syncPanels(triggerRender: false);
  }

  static Future<List<frb.StudioTonePresetInfo>> _defaultListTonePresets() async {
    await ensureRustLibInitialized();
    return frb.listTonePresets();
  }

  static Future<frb.PreviewResponse> _defaultRenderEncoded(
    frb.EncodedPreviewRequest req,
  ) async {
    await ensureRustLibInitialized();
    return frb.renderPreviewEncoded(req: req);
  }

  static Future<frb.PreviewResponse> _defaultRenderRgba(
    frb.PreviewRequest req,
  ) async {
    await ensureRustLibInitialized();
    return frb.renderPreviewRgba(req: req);
  }

  static Future<frb.PreviewResponse> _defaultRenderSmartCropEncoded(
    frb.SmartCropEncodedPreviewRequest req,
  ) async {
    await ensureRustLibInitialized();
    return frb.smartCropRenderEncoded(req: req);
  }

  static Future<void> _defaultSavePreset({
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
        defaultDitherMethod: ditherMethodId,
        defaultDbsPasses: dbsPasses,
        defaultTonePreset: tonePresetId,
        defaultFitMode: fitMode,
        showTelemetryCharts: current.showTelemetryCharts,
      ),
    );
  }

  static void _defaultRgbaDecode(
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

  final BleBridgeController _ble;
  final ImageIntakeController _intake;
  final String? _initialDeviceKey;
  final OnEditorSendCompleted? onSendCompleted;
  final ListTonePresetsFn _listTonePresets;
  final RenderEncodedFn _renderEncoded;
  final RenderRgbaFn _renderRgba;
  final RenderSmartCropEncodedFn _renderSmartCropEncoded;
  final SaveEditorPresetFn _savePresetFn;
  final Duration _debounce;
  final bool _enableAlgorithmThumbnails;
  final bool _useNativePreviewSurface;
  bool _desktopLayoutActive = true;

  late final PreviewImageSlot _previewSlot;
  late final PreviewImageSlot _sourceSlot;
  late final Map<String, PreviewImageSlot> _thumbSlots;
  final PreviewSurfaceClient _surfaceClient = const PreviewSurfaceClient();
  int? _previewTextureId;
  int _previewTextureWidth = 0;
  int _previewTextureHeight = 0;
  bool _hasTextureFrame = false;

  _EditorLifecycle _lifecycle = const _EditorUninitialized();
  bool get _disposed => _lifecycle is _EditorDisposed;
  bool get _initialized => switch (_lifecycle) {
    _EditorUninitialized() => false,
    _EditorReady() => true,
    _EditorDisposed(:final wasInitialized) => wasInitialized,
  };
  PhotoEditorMobileStep _mobileStep;
  List<frb.StudioTonePresetInfo> _presets = const [];
  List<EditorPanelTarget> _panels = kOfflineReferencePanels;
  EditorPanelTarget _selectedPanel = EditorPanelTarget.fallbackSpectra6;
  int? _colorSchemeOverride;
  bool _overlayHeaderEnabled = false;
  String? _savedPresetMessage;

  Uint8List? _encodedBytes;
  BigInt? _sourceHandle;
  (int, int, int, String)? _sourceHandleKey;

  String? _activePresetId = 'auto';
  bool _autoContrast = true;
  double _shadowBoost = 0.0;
  double _highlightCompress = 0.0;
  double _gamma = 1.0;
  double _contrast = 1.0;
  double _exposure = 1.0;
  double _sharpen = 0.0;
  double _vibrance = 0.0;
  double _saturation = 1.0;

  String _ditherMethodId = 'atkinson';
  int? _selectedDriveMode;
  bool _refineDithering = true;
  int _dbsPasses = 2;
  int _mattePx = 0;

  String _fitMode = 'cover';
  int _rotationDeg = 0;
  double _userRotationDeg = 0.0;
  bool _flipHorizontal = false;
  bool _flipVertical = false;
  int _renderedRotationDeg = 0;
  double _renderedUserRotationDeg = 0.0;
  bool _renderedFlipHorizontal = false;
  bool _renderedFlipVertical = false;
  bool _saliencyFraming = false;
  String _aspectPreset = 'panel';
  SmartCropRect? _manualCropRect;

  bool _splitEnabled = false;
  double _curtainPosition = 0.5;
  bool _zoom1to1 = false;

  BigInt _generation = BigInt.zero;
  BigInt _sourceDecodeGen = BigInt.zero;
  BigInt _thumbGeneration = BigInt.zero;
  _ThumbsPhase _thumbsPhase = const _ThumbsIdle();
  bool get _thumbsInFlight => _thumbsPhase is _ThumbsInFlight;
  bool get _thumbsPending => switch (_thumbsPhase) {
    _ThumbsIdle() => false,
    _ThumbsPending() => true,
    _ThumbsInFlight(:final hasPending) => hasPending,
  };
  void _setThumbsPending(bool pending) {
    _thumbsPhase = switch (_thumbsPhase) {
      _ThumbsInFlight() => _ThumbsInFlight(hasPending: pending),
      _ThumbsIdle() || _ThumbsPending() =>
        pending ? const _ThumbsPending() : const _ThumbsIdle(),
    };
  }

  Completer<void>? _thumbDrainCompleter;
  bool _isRendering = false;
  String? _renderError;
  int? _elapsedMs;
  String? _paletteId;
  bool _paletteMeasured = false;
  String? _fingerprintHex;
  Uint8List? _latestPreviewRgba;
  Uint8List? _latestSourceRgba;
  final Map<String, Uint8List> _latestThumbRgba = {};
  int _latestPreviewWidth = 0;
  int _latestPreviewHeight = 0;

  bool _isSending = false;
  String? _sendStatusMessage;
  String? _sendError;
  frb_ble.TransferSessionReport? _lastSendReport;
  Timer? _debounceTimer;
  Timer? _refineTimer;

  _RenderPhase _renderPhase = const _RenderIdle();
  bool get _renderInFlight =>
      _renderPhase is _RenderInFlight ||
      _renderPhase is _RenderInFlightWithPending;
  bool get _pendingRender =>
      _renderPhase is _RenderScheduled ||
      _renderPhase is _RenderInFlightWithPending;
  bool get _pendingRefinePass => switch (_renderPhase) {
    _RenderScheduled(:final refinePass) => refinePass,
    _RenderInFlightWithPending(:final pendingRefinePass) => pendingRefinePass,
    _RenderIdle() || _RenderInFlight() => false,
  };
  void _queuePendingRender({required bool refinePass}) {
    _renderPhase = switch (_renderPhase) {
      _RenderInFlight() || _RenderInFlightWithPending() =>
        _RenderInFlightWithPending(pendingRefinePass: refinePass),
      _RenderIdle() ||
      _RenderScheduled() => _RenderScheduled(refinePass: refinePass),
    };
  }

  void _clearPendingRender() {
    _renderPhase = switch (_renderPhase) {
      _RenderInFlightWithPending() => const _RenderInFlight(),
      _RenderScheduled() => const _RenderIdle(),
      final other => other,
    };
  }

  Completer<void>? _renderDrainCompleter;

  BleBridgeController get ble => _ble;
  ImageIntakeController get intake => _intake;
  bool get isInitialized => _initialized;
  PhotoEditorMobileStep get mobileStep => _mobileStep;
  List<frb.StudioTonePresetInfo> get presets => _presets;
  List<EditorPanelTarget> get panels => _panels;
  EditorPanelTarget get selectedPanel => _selectedPanel;
  int? get colorSchemeOverride => _colorSchemeOverride;
  bool get overlayHeaderEnabled => _overlayHeaderEnabled;
  String? get savedPresetMessage => _savedPresetMessage;
  bool get hasPhoto => _encodedBytes != null && _encodedBytes!.isNotEmpty;
  Uint8List? get encodedBytes => _encodedBytes;
  Uint8List? get latestSourceRgba => _latestSourceRgba;
  BigInt? get sourceHandle => _sourceHandle;

  String? get activePresetId => _activePresetId;
  bool get autoContrast => _autoContrast;
  double get shadowBoost => _shadowBoost;
  double get highlightCompress => _highlightCompress;
  double get gamma => _gamma;
  double get contrast => _contrast;
  double get exposure => _exposure;
  double get sharpen => _sharpen;
  double get vibrance => _vibrance;
  double get saturation => _saturation;

  String get ditherMethodId => _ditherMethodId;
  int? get selectedDriveMode => _selectedDriveMode;
  frb_ble.DisplayDriveMode? get activeDriveMode {
    final idx = _selectedDriveMode;
    if (idx == null) return null;
    return _selectedPanel.driveModes
        .where((m) => m.modeIndex == idx && m.supported)
        .firstOrNull;
  }

  int get effectiveColorSchemeWire =>
      _colorSchemeOverride ??
      activeDriveMode?.colorSchemeWire ??
      _selectedPanel.colorSchemeWire;
  bool get isEffectiveMonochrome =>
      effectiveColorSchemeWire == 0 ||
      effectiveColorSchemeWire == 5 ||
      effectiveColorSchemeWire == 6;
  String get effectiveSchemeLabel =>
      _selectedPanel.schemeLabelFor(overrideWire: effectiveColorSchemeWire);
  String get effectiveRefreshMode {
    final name = activeDriveMode?.name.toLowerCase() ?? '';
    if (name == 'fast') return 'fast';
    if (name == 'partial') return 'partial';
    return 'full';
  }

  bool get refineDithering => _refineDithering;
  int get dbsPasses => _dbsPasses;
  int get mattePx => _mattePx;

  String get fitMode => _fitMode;
  int get rotationDeg => _rotationDeg;
  double get userRotationDeg => _userRotationDeg;
  bool get flipHorizontal => _flipHorizontal;
  bool get flipVertical => _flipVertical;
  double get pendingRotationDeltaDeg =>
      (_rotationDeg + _userRotationDeg) -
      (_renderedRotationDeg + _renderedUserRotationDeg);
  bool get pendingFlipHorizontalDelta =>
      _flipHorizontal != _renderedFlipHorizontal;
  bool get pendingFlipVerticalDelta => _flipVertical != _renderedFlipVertical;
  bool get saliencyFraming => _saliencyFraming;
  String get aspectPreset => _aspectPreset;
  SmartCropRect? get manualCropRect => _manualCropRect;
  bool get hasCustomGeometry =>
      _userRotationDeg.abs() > 0.01 ||
      _flipHorizontal ||
      _flipVertical ||
      _saliencyFraming ||
      _aspectPreset != 'panel' ||
      _manualCropRect != null;

  bool get splitEnabled => _splitEnabled;
  double get curtainPosition => _curtainPosition;
  bool get zoom1to1 => _zoom1to1;

  ui.Image? get previewImage => _previewSlot.image;
  ui.Image? get sourceImage => _sourceSlot.image;
  ui.Image? algorithmThumbnailFor(String algorithmId) =>
      _thumbSlots[algorithmId]?.image;
  bool hasAlgorithmThumbnail(String algorithmId) =>
      _thumbSlots[algorithmId]?.image != null ||
      _latestThumbRgba.containsKey(algorithmId);
  int? get previewTextureId => _previewTextureId;
  int get previewTextureWidth => _previewTextureWidth;
  int get previewTextureHeight => _previewTextureHeight;
  bool get hasTextureFrame => _hasTextureFrame;
  bool get hasPreviewOutput =>
      (_previewTextureId != null && _hasTextureFrame) ||
      _previewSlot.image != null ||
      _latestPreviewRgba != null;
  bool get isRendering => _isRendering;
  String? get renderError => _renderError;
  int? get elapsedMs => _elapsedMs;
  String? get paletteId => _paletteId;
  bool get paletteMeasured => _paletteMeasured;
  String? get fingerprintHex => _fingerprintHex;
  bool get isSending =>
      _isSending ||
      (_selectedPanel.deviceKey != null &&
          _ble.isUploadingDevice(_selectedPanel.deviceKey!));
  String? get sendStatusMessage => _sendStatusMessage;
  String? get sendError => _sendError;
  frb_ble.TransferSessionReport? get lastSendReport => _lastSendReport;

  /// Exports current editing adjustments as portable `OD-150` [ImageRenderOverrides].
  ImageRenderOverrides toImageRenderOverrides() {
    final crop = _manualCropRect;
    return ImageRenderOverrides(
      fitMode: _fitMode,
      rotationDeg: _rotationDeg,
      crop: crop == null
          ? null
          : CropRect(
              left: crop.x,
              top: crop.y,
              width: crop.width,
              height: crop.height,
            ),
      algorithm: _ditherMethodId,
      autoContrast: _autoContrast,
      contrast: _contrast,
      exposure: _exposure,
      saturation: isEffectiveMonochrome ? 1.0 : _saturation,
      refreshMode: effectiveRefreshMode,
    );
  }

  void setDesktopLayoutActive(bool active) =>
      _setDesktopLayoutActiveImpl(active);

  void setMobileStep(PhotoEditorMobileStep step) => _setMobileStepImpl(step);

  void setOverlayHeaderEnabled(bool enabled) {
    if (_disposed || _overlayHeaderEnabled == enabled) return;
    _overlayHeaderEnabled = enabled;
    _safeNotify();
  }

  Future<void> setColorSchemeOverride(int? wire) async {
    if (_disposed || _colorSchemeOverride == wire) return;
    _colorSchemeOverride = wire;
    if (hasPhoto) {
      await _scheduleRender(immediate: true);
    } else {
      _safeNotify();
    }
  }

  Future<void> initialize() async {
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
      _renderError = 'Failed to load Rust presets: $err';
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

  void _onBleChanged() {
    if (!_disposed) _syncPanels(triggerRender: true);
  }

  void _onIntakeItemsChanged() {
    if (!_disposed) _safeNotify();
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
      nextSelected = built.where((p) => p.deviceKey == preferredKey).firstOrNull;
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

  Future<void> selectPanel(String panelId) => _selectPanelImpl(panelId);

  Future<void> selectDriveMode(int? modeIndex) =>
      _selectDriveModeImpl(modeIndex);

  Future<void> pickPhoto() async {
    if (_disposed) return;
    await _intake.pickSingle();
    if (_disposed) return;
    final bytes = _intake.selectedBytes;
    if (bytes != null && bytes.isNotEmpty) await setEncodedPhoto(bytes);
  }

  Future<void> browseGallery() async {
    if (_disposed) return;
    await _intake.pickMultiple();
    if (_disposed) return;
    final bytes = _intake.selectedBytes;
    if (bytes != null && bytes.isNotEmpty) await setEncodedPhoto(bytes);
  }

  Future<void> selectGalleryItem(int index) async {
    if (_disposed || index < 0 || index >= _intake.items.length) return;
    await _intake.selectIndex(index);
    if (_disposed) return;
    final bytes = _intake.selectedBytes;
    if (bytes != null && bytes.isNotEmpty) await setEncodedPhoto(bytes);
  }

  Future<void> setEncodedPhoto(Uint8List bytes) => _setEncodedPhotoImpl(bytes);

  Future<void> applyPreset(frb.StudioTonePresetInfo preset) async {
    if (_disposed) return;
    _activePresetId = preset.id;
    _applyPresetFields(preset);
    await _scheduleRender(immediate: true);
  }

  Future<void> setTone({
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
  }) => _setToneImpl(
    autoContrast: autoContrast,
    shadowBoost: shadowBoost,
    highlightCompress: highlightCompress,
    gamma: gamma,
    contrast: contrast,
    exposure: exposure,
    sharpen: sharpen,
    vibrance: vibrance,
    saturation: saturation,
    immediate: immediate,
  );

  Future<void> selectDitherMethod(String methodId) async {
    if (_disposed || _ditherMethodId == methodId) return;
    _ditherMethodId = methodId;
    await _scheduleRender(immediate: true, refreshThumbnails: false);
  }

  Future<void> setDbs({
    bool? enabled,
    int? passes,
    bool immediate = false,
  }) async {
    if (_disposed) return;
    if (enabled != null) _refineDithering = enabled;
    if (passes != null) _dbsPasses = passes.clamp(0, 10);
    await _scheduleRender(immediate: immediate, refreshThumbnails: false);
  }

  Future<void> setMattePx(int px, {bool immediate = false}) async {
    if (_disposed) return;
    _mattePx = px.clamp(0, 48);
    await _scheduleRender(immediate: immediate, refreshThumbnails: false);
  }

  Future<void> setGeometry({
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
  }) => _setGeometryImpl(
    fitMode: fitMode,
    rotationDeg: rotationDeg,
    userRotationDeg: userRotationDeg,
    flipHorizontal: flipHorizontal,
    flipVertical: flipVertical,
    saliencyFraming: saliencyFraming,
    aspectPreset: aspectPreset,
    manualCropRect: manualCropRect,
    clearManualCrop: clearManualCrop,
    immediate: immediate,
  );

  Future<void> resetGeometry() => setGeometry(
    fitMode: 'cover',
    rotationDeg: 0,
    userRotationDeg: 0.0,
    flipHorizontal: false,
    flipVertical: false,
    saliencyFraming: false,
    aspectPreset: 'panel',
    clearManualCrop: true,
    immediate: true,
  );

  void toggleZoom1to1() {
    if (_disposed) return;
    _zoom1to1 = !_zoom1to1;
    _safeNotify();
  }

  void setZoom1to1(bool enabled) {
    if (_disposed || _zoom1to1 == enabled) return;
    _zoom1to1 = enabled;
    _safeNotify();
  }

  void setSplitEnabled(bool enabled) {
    if (_disposed || _splitEnabled == enabled) return;
    _splitEnabled = enabled;
    _safeNotify();
  }

  void setCurtainPosition(double fraction) {
    if (_disposed) return;
    final clamped = fraction.clamp(0.0, 1.0);
    if ((clamped - _curtainPosition).abs() < 1e-6) return;
    _curtainPosition = clamped;
    _safeNotify();
  }

  Future<bool> savePreset() => _savePresetImpl();

  void _invalidateSourceHandle() {
    _sourceHandle = null;
    _sourceHandleKey = null;
  }

  void _cancelRenderTimers() {
    _debounceTimer?.cancel();
    _debounceTimer = null;
    _refineTimer?.cancel();
    _refineTimer = null;
  }

  void _disposePreviewSurface() {
    final texId = _previewTextureId;
    _previewTextureId = null;
    _hasTextureFrame = false;
    if (texId != null) {
      unawaited(_surfaceClient.dispose(texId));
    }
  }

  Future<bool> send() => _sendImpl();

  /// Waits for any queued or in-flight Rust mini-thumbnail renders to settle.
  Future<void> waitForPendingThumbnails() async {
    final c = _thumbDrainCompleter;
    if (c != null) {
      await c.future;
    }
  }

  /// Sends an already exact-sized (`width × height`) Rust-cropped RGBA8888
  /// buffer (`OD-56` upward flick-to-send) through the normal upload queue.
  Future<frb_ble.TransferSessionReport?> sendPreCroppedFrame({
    required int width,
    required int height,
    required Uint8List croppedRgba,
    required Uint8List previewRgba,
    required String fingerprintHex,
    String? refreshModeOverride,
  }) => _sendPreCroppedRgbaImpl(
    width: width,
    height: height,
    croppedRgba: croppedRgba,
    previewRgba: previewRgba,
    fingerprintHex: fingerprintHex,
    refreshModeOverride: refreshModeOverride,
  );

  void _safeNotify() {
    if (!_disposed) notifyListeners();
  }

  @override
  void dispose() {
    _lifecycle = _EditorDisposed(wasInitialized: _initialized);
    _clearPendingRender();
    _setThumbsPending(false);
    _cancelRenderTimers();
    _disposePreviewSurface();
    final drain = _renderDrainCompleter;
    _renderDrainCompleter = null;
    if (drain != null && !drain.isCompleted) drain.complete();
    final thumbDrain = _thumbDrainCompleter;
    _thumbDrainCompleter = null;
    if (thumbDrain != null && !thumbDrain.isCompleted) thumbDrain.complete();
    _ble.removeListener(_onBleChanged);
    _intake.removeListener(_onIntakeItemsChanged);
    _previewSlot.dispose();
    _sourceSlot.dispose();
    for (final slot in _thumbSlots.values) {
      slot.dispose();
    }
    _latestThumbRgba.clear();
    _encodedBytes = null;
    _latestPreviewRgba = null;
    _latestSourceRgba = null;
    super.dispose();
  }
}
