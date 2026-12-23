// ignore_for_file: prefer_initializing_formals
import 'dart:async';
import 'dart:ui' as ui;

import 'package:flutter/foundation.dart';

import '../ble/universal_ble_adapter.dart';
import '../bridge/studio_bridge.dart';
import '../intake/image_intake.dart';
import '../rust/api.dart' as frb;
import '../rust/ble.dart' as frb_ble;
import '../rust/lab.dart' as frb_lab;
import '../rust/prefs.dart' as frb_prefs;
import '../shell/preview_image_cache.dart';
import 'photo_editor_models.dart';

export 'photo_editor_models.dart';

part 'photo_editor_render.dart';

/// Single authoritative controller for the ONE unified Guy-Sie Photo Editor.
///
/// Zero Dart image math: all tone curves, OKLab mapping, cropping, rotation,
/// saliency framing, standard dithering, and experimental `od-dither-lab`
/// methods execute inside Rust via FRB with zero-copy `source_handle` ticks.
class PhotoEditorController extends ChangeNotifier {
  PhotoEditorController({
    required BleBridgeController ble,
    required ImageIntakeController intake,
    String? initialDeviceKey,
    frb_prefs.StudioAppPrefs? initialPrefs,
    this.onSendCompleted,
    ListTonePresetsFn? listTonePresets,
    ListLabMethodsFn? listLabMethods,
    RenderEncodedFn? renderEncoded,
    RenderRgbaFn? renderRgba,
    RenderSmartCropEncodedFn? renderSmartCropEncoded,
    RenderLabFn? renderLab,
    RgbaPreviewDecoder? imageDecoder,
    Duration debounce = const Duration(milliseconds: 24),
  }) : _ble = ble,
       _intake = intake,
       _initialDeviceKey = initialDeviceKey,
       _listTonePresets = listTonePresets ?? _defaultListTonePresets,
       _listLabMethods = listLabMethods ?? _defaultListLabMethods,
       _renderEncoded = renderEncoded ?? _defaultRenderEncoded,
       _renderRgba = renderRgba ?? _defaultRenderRgba,
       _renderSmartCropEncoded =
           renderSmartCropEncoded ?? _defaultRenderSmartCropEncoded,
       _renderLab = renderLab ?? _defaultRenderLab,
       _debounce = debounce {
    final decoder = imageDecoder ?? _defaultRgbaDecode;
    _previewSlot = PreviewImageSlot(onUpdated: _safeNotify, decoder: decoder);
    _sourceSlot = PreviewImageSlot(onUpdated: _safeNotify, decoder: decoder);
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
    _syncPanels(triggerRender: false);
  }

  static Future<List<frb.StudioTonePresetInfo>> _defaultListTonePresets() async {
    await ensureRustLibInitialized();
    return frb.listTonePresets();
  }

  static Future<List<frb_lab.DitherLabMethodInfo>> _defaultListLabMethods() async {
    await ensureRustLibInitialized();
    return frb.ditherLabListMethods();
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

  static Future<frb_lab.DitherLabRenderResponse> _defaultRenderLab(
    frb_lab.DitherLabRenderRequest req,
  ) async {
    await ensureRustLibInitialized();
    return frb.ditherLabRender(req: req);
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
  final ListLabMethodsFn _listLabMethods;
  final RenderEncodedFn _renderEncoded;
  final RenderRgbaFn _renderRgba;
  final RenderSmartCropEncodedFn _renderSmartCropEncoded;
  final RenderLabFn _renderLab;
  final Duration _debounce;

  late final PreviewImageSlot _previewSlot;
  late final PreviewImageSlot _sourceSlot;

  bool _disposed = false;
  bool _initialized = false;
  List<frb.StudioTonePresetInfo> _presets = const [];
  List<frb_lab.DitherLabMethodInfo> _labMethods = const [];
  List<EditorPanelTarget> _panels = const [EditorPanelTarget.fallbackSpectra6];
  EditorPanelTarget _selectedPanel = EditorPanelTarget.fallbackSpectra6;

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
  bool _refineDithering = true;
  int _dbsPasses = 2;
  int _mattePx = 0;

  String _fitMode = 'cover';
  int _rotationDeg = 0;
  double _userRotationDeg = 0.0;
  bool _flipHorizontal = false;
  bool _flipVertical = false;
  bool _saliencyFraming = false;

  bool _splitEnabled = false;
  double _curtainPosition = 0.5;
  bool _zoom1to1 = false;

  BigInt _generation = BigInt.zero;
  BigInt _sourceDecodeGen = BigInt.zero;
  bool _isRendering = false;
  String? _renderError;
  int? _elapsedMs;
  String? _paletteId;
  bool _paletteMeasured = false;
  String? _fingerprintHex;
  Uint8List? _latestPreviewRgba;
  int _latestPreviewWidth = 0;
  int _latestPreviewHeight = 0;

  bool _isSending = false;
  String? _sendStatusMessage;
  String? _sendError;
  frb_ble.TransferSessionReport? _lastSendReport;
  Timer? _debounceTimer;

  BleBridgeController get ble => _ble;
  bool get isInitialized => _initialized;
  List<frb.StudioTonePresetInfo> get presets => _presets;
  List<frb_lab.DitherLabMethodInfo> get labMethods => _labMethods;
  List<EditorPanelTarget> get panels => _panels;
  EditorPanelTarget get selectedPanel => _selectedPanel;
  bool get hasPhoto => _encodedBytes != null && _encodedBytes!.isNotEmpty;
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
  bool get isLabMethodSelected =>
      _labMethods.any((m) => m.id == _ditherMethodId);
  bool get refineDithering => _refineDithering;
  int get dbsPasses => _dbsPasses;
  int get mattePx => _mattePx;

  String get fitMode => _fitMode;
  int get rotationDeg => _rotationDeg;
  double get userRotationDeg => _userRotationDeg;
  bool get flipHorizontal => _flipHorizontal;
  bool get flipVertical => _flipVertical;
  bool get saliencyFraming => _saliencyFraming;
  bool get hasCustomGeometry =>
      _userRotationDeg.abs() > 0.01 ||
      _flipHorizontal ||
      _flipVertical ||
      _saliencyFraming;

  bool get splitEnabled => _splitEnabled;
  double get curtainPosition => _curtainPosition;
  bool get zoom1to1 => _zoom1to1;

  ui.Image? get previewImage => _previewSlot.image;
  ui.Image? get sourceImage => _sourceSlot.image;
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

  Future<void> initialize() async {
    if (_disposed || _initialized) return;
    try {
      final results = await Future.wait([
        _listTonePresets(),
        _listLabMethods(),
      ]);
      if (_disposed) return;
      _presets = List.unmodifiable(
        results[0] as List<frb.StudioTonePresetInfo>,
      );
      _labMethods = List.unmodifiable(
        results[1] as List<frb_lab.DitherLabMethodInfo>,
      );
      if (_activePresetId != null) {
        final match = _presets
            .where((p) => p.id == _activePresetId)
            .firstOrNull;
        if (match != null) _applyPresetFields(match);
      }
    } catch (err) {
      if (_disposed) return;
      _renderError = 'Failed to load Rust presets/methods: $err';
    }
    _initialized = true;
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

  void _syncPanels({required bool triggerRender}) {
    final built = <EditorPanelTarget>[];
    for (final tag in _ble.visibleTags) {
      final cfg = _ble.cachedConfigFor(tag.deviceKey);
      built.add(
        EditorPanelTarget(
          id: tag.deviceKey,
          deviceKey: tag.deviceKey,
          name: cfg?.friendlyName ?? tag.localName ?? tag.deviceKey,
          width: (cfg != null && cfg.panelWidth > 0) ? cfg.panelWidth : 800,
          height: (cfg != null && cfg.panelHeight > 0) ? cfg.panelHeight : 480,
          colorSchemeWire: cfg?.colorSchemeWire ?? 4,
          connected:
              _ble.isHeard(tag.deviceKey) ||
              _ble.isLanReachable(tag.deviceKey),
        ),
      );
    }
    if (built.isEmpty) built.add(EditorPanelTarget.fallbackSpectra6);

    final preferredKey =
        _selectedPanel.deviceKey ??
        _initialDeviceKey ??
        _ble.selectedTag?.deviceKey;
    final nextSelected =
        built.where((p) => p.deviceKey == preferredKey).firstOrNull ??
        built.first;

    final dimsChanged =
        _selectedPanel.width != nextSelected.width ||
        _selectedPanel.height != nextSelected.height;
    final schemeChanged =
        _selectedPanel.colorSchemeWire != nextSelected.colorSchemeWire;
    _panels = List.unmodifiable(built);
    _selectedPanel = nextSelected;
    if (dimsChanged) _invalidateSourceHandle();
    if (triggerRender && (dimsChanged || schemeChanged) && hasPhoto) {
      unawaited(_scheduleRender(immediate: true));
    } else {
      _safeNotify();
    }
  }

  Future<void> selectPanel(String panelId) async {
    if (_disposed) return;
    final next = _panels.where((p) => p.id == panelId).firstOrNull;
    if (next == null || next.id == _selectedPanel.id) return;
    final dimsChanged =
        _selectedPanel.width != next.width ||
        _selectedPanel.height != next.height;
    _selectedPanel = next;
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

  Future<void> pickPhoto() async {
    if (_disposed) return;
    await _intake.pickSingle();
    if (_disposed) return;
    final bytes = _intake.selectedBytes;
    if (bytes != null && bytes.isNotEmpty) await setEncodedPhoto(bytes);
  }

  Future<void> setEncodedPhoto(Uint8List bytes) async {
    if (_disposed || bytes.isEmpty) return;
    _encodedBytes = bytes;
    _invalidateSourceHandle();
    _sendError = null;
    _sendStatusMessage = null;
    await _scheduleRender(immediate: true);
  }

  Future<void> applyPreset(frb.StudioTonePresetInfo preset) async {
    if (_disposed) return;
    _activePresetId = preset.id;
    _applyPresetFields(preset);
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

  Future<void> setTone({
    bool? autoContrast,
    double? shadowBoost,
    double? highlightCompress,
    double? gamma,
    double? contrast,
    double? exposure,
    double? sharpen,
    double? vibrance,
    bool immediate = false,
  }) async {
    if (_disposed) return;
    _activePresetId = null;
    if (autoContrast != null) _autoContrast = autoContrast;
    if (shadowBoost != null) _shadowBoost = shadowBoost;
    if (highlightCompress != null) _highlightCompress = highlightCompress;
    if (gamma != null) _gamma = gamma;
    if (contrast != null) _contrast = contrast;
    if (exposure != null) _exposure = exposure;
    if (sharpen != null) _sharpen = sharpen;
    if (vibrance != null) _vibrance = vibrance;
    await _scheduleRender(immediate: immediate);
  }

  Future<void> selectDitherMethod(String methodId) async {
    if (_disposed || _ditherMethodId == methodId) return;
    _ditherMethodId = methodId;
    await _scheduleRender(immediate: true);
  }

  Future<void> setDbs({bool? enabled, int? passes, bool immediate = false}) async {
    if (_disposed) return;
    if (enabled != null) _refineDithering = enabled;
    if (passes != null) _dbsPasses = passes.clamp(0, 10);
    await _scheduleRender(immediate: immediate);
  }

  Future<void> setMattePx(int px, {bool immediate = false}) async {
    if (_disposed) return;
    _mattePx = px.clamp(0, 48);
    await _scheduleRender(immediate: immediate);
  }

  Future<void> setGeometry({
    String? fitMode,
    int? rotationDeg,
    double? userRotationDeg,
    bool? flipHorizontal,
    bool? flipVertical,
    bool? saliencyFraming,
    bool immediate = true,
  }) async {
    if (_disposed) return;
    if (fitMode != null) _fitMode = fitMode;
    if (rotationDeg != null) _rotationDeg = rotationDeg % 360;
    if (userRotationDeg != null) {
      _userRotationDeg = userRotationDeg.clamp(-45.0, 45.0);
    }
    if (flipHorizontal != null) _flipHorizontal = flipHorizontal;
    if (flipVertical != null) _flipVertical = flipVertical;
    if (saliencyFraming != null) _saliencyFraming = saliencyFraming;
    _invalidateSourceHandle();
    await _scheduleRender(immediate: immediate);
  }

  Future<void> resetGeometry() => setGeometry(
    fitMode: 'cover',
    rotationDeg: 0,
    userRotationDeg: 0.0,
    flipHorizontal: false,
    flipVertical: false,
    saliencyFraming: false,
    immediate: true,
  );

  void toggleZoom1to1() {
    if (_disposed) return;
    _zoom1to1 = !_zoom1to1;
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

  void _invalidateSourceHandle() {
    _sourceHandle = null;
    _sourceHandleKey = null;
  }

  Future<void> _scheduleRender({required bool immediate}) async {
    if (_disposed) return;
    _debounceTimer?.cancel();
    _debounceTimer = null;
    if (!hasPhoto) {
      _safeNotify();
      return;
    }
    final gen = _generation + BigInt.one;
    _generation = gen;
    _isRendering = true;
    _renderError = null;
    _safeNotify();

    if (!immediate && _debounce > Duration.zero) {
      final completer = Completer<void>();
      _debounceTimer = Timer(_debounce, () async {
        if (!_disposed && gen == _generation) await _dispatchRender(gen);
        if (!completer.isCompleted) completer.complete();
      });
      return completer.future;
    }
    await _dispatchRender(gen);
  }

  Future<bool> send() => _sendImpl();

  void _safeNotify() {
    if (!_disposed) notifyListeners();
  }

  @override
  void dispose() {
    _disposed = true;
    _debounceTimer?.cancel();
    _debounceTimer = null;
    _ble.removeListener(_onBleChanged);
    _previewSlot.dispose();
    _sourceSlot.dispose();
    _encodedBytes = null;
    _latestPreviewRgba = null;
    super.dispose();
  }
}
