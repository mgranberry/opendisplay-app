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
import '../shell/preview_image_cache.dart';
import 'dither_lab_models.dart';

export 'dither_lab_models.dart';

/// Single authoritative controller for the isolated Dither Lab A/B workbench.
///
/// Zero Dart image/dither math: all halftoning, palette lookup, and source
/// handle caching live in Rust (`od-dither-lab` via `od-bridge`), and panel
/// uploads reuse the real [BleBridgeController] / [TransportRunner] path.
class DitherLabController extends ChangeNotifier {
  DitherLabController({
    required BleBridgeController ble,
    ImageIntakeController? intake,
    DitherLabMethodLister? listMethods,
    DitherLabRenderer? renderLab,
    RgbaPreviewDecoder? imageDecoder,
    Duration debounce = const Duration(milliseconds: 24),
  }) : _ble = ble,
       _intake = intake,
       _listMethods = listMethods ?? _defaultListMethods,
       _renderLab = renderLab ?? _defaultRenderLab,
       _debounce = debounce {
    final decoder = imageDecoder ?? _defaultRgbaDecode;
    _previewSlot = PreviewImageSlot(onUpdated: _safeNotify, decoder: decoder);
    _sourceSlot = PreviewImageSlot(onUpdated: _safeNotify, decoder: decoder);
    _ble.addListener(_onBleChanged);
    _syncPanelsFromRegistry(triggerRender: false);
  }

  static Future<List<frb_lab.DitherLabMethodInfo>> _defaultListMethods() async {
    await ensureRustLibInitialized();
    return frb.ditherLabListMethods();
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
  ) => ui.decodeImageFromPixels(pixels, width, height, ui.PixelFormat.rgba8888, onDecoded);

  final BleBridgeController _ble;
  final ImageIntakeController? _intake;
  final DitherLabMethodLister _listMethods;
  final DitherLabRenderer _renderLab;
  final Duration _debounce;
  late final PreviewImageSlot _previewSlot;
  late final PreviewImageSlot _sourceSlot;

  bool _disposed = false;
  bool _initialized = false;
  List<frb_lab.DitherLabMethodInfo> _methods = const [];
  List<DitherLabPanelTarget> _panels = const [DitherLabPanelTarget.offlineSpectra6];
  DitherLabPanelTarget _selectedPanel = DitherLabPanelTarget.offlineSpectra6;
  String _methodId = '';
  frb_lab.DitherLabParams _params = kDefaultDitherLabParams;
  Uint8List? _encodedBytes;
  BigInt? _sourceHandle;
  (int, int)? _sourceHandleDims;
  bool _splitEnabled = true;
  double _curtainPosition = 0.5;
  BigInt _generation = BigInt.zero;
  BigInt _sourceDecodeGen = BigInt.zero;
  bool _isRendering = false;
  String? _renderError;
  int? _elapsedMs;
  String? _paletteId;
  bool _paletteMeasured = false;
  String? _notes;
  String? _fingerprintHex;
  bool _isSending = false;
  String? _sendStatusMessage;
  String? _sendError;
  frb_ble.TransferSessionReport? _lastSendReport;
  Timer? _debounceTimer;

  BleBridgeController get ble => _ble;
  bool get isInitialized => _initialized;
  List<frb_lab.DitherLabMethodInfo> get methods => _methods;
  List<DitherLabPanelTarget> get panels => _panels;
  DitherLabPanelTarget get selectedPanel => _selectedPanel;
  String get methodId => _methodId;
  frb_lab.DitherLabParams get params => _params;
  bool get hasPhoto => _encodedBytes != null && _encodedBytes!.isNotEmpty;
  Uint8List? get encodedBytes => _encodedBytes;
  BigInt? get sourceHandle => _sourceHandle;
  bool get splitEnabled => _splitEnabled;
  double get curtainPosition => _curtainPosition;
  ui.Image? get previewImage => _previewSlot.image;
  ui.Image? get sourceImage => _sourceSlot.image;
  bool get isRendering => _isRendering;
  String? get renderError => _renderError;
  int? get elapsedMs => _elapsedMs;
  String? get paletteId => _paletteId;
  bool get paletteMeasured => _paletteMeasured;
  String? get notes => _notes;
  String? get fingerprintHex => _fingerprintHex;
  bool get isSending =>
      _isSending ||
      (_selectedPanel.deviceKey != null &&
          _ble.isUploadingDevice(_selectedPanel.deviceKey!));
  String? get sendStatusMessage => _sendStatusMessage;
  String? get sendError => _sendError;
  frb_ble.TransferSessionReport? get lastSendReport => _lastSendReport;
  bool get isDefaultParams => _params == kDefaultDitherLabParams;

  frb_lab.DitherLabMethodInfo? get selectedMethodInfo =>
      _methods.where((m) => m.id == _methodId).firstOrNull;

  Future<void> initialize() async {
    if (_disposed || _initialized) return;
    try {
      final loaded = await _listMethods();
      if (_disposed) return;
      _methods = List.unmodifiable(loaded);
      if (_methodId.isEmpty && _methods.isNotEmpty) {
        _methodId = _methods.first.id;
      }
    } catch (err) {
      if (_disposed) return;
      _renderError = 'Failed to load Dither Lab methods: $err';
    }
    _initialized = true;
    _syncPanelsFromRegistry(triggerRender: false);

    final existingPhoto = _intake?.selectedBytes;
    if (existingPhoto != null &&
        existingPhoto.isNotEmpty &&
        _encodedBytes == null) {
      await setEncodedPhoto(existingPhoto);
    } else {
      _safeNotify();
    }
  }

  void _onBleChanged() {
    if (!_disposed) _syncPanelsFromRegistry(triggerRender: true);
  }

  void _syncPanelsFromRegistry({required bool triggerRender}) {
    final built = buildLabPanelsFromBle(_ble);
    final prev = _selectedPanel;
    final nextSelected = resolveSelectedLabPanel(
      panels: built,
      previous: prev,
      bleSelectedKey: _ble.selectedTag?.deviceKey,
    );

    final dimsChanged =
        prev.width != nextSelected.width || prev.height != nextSelected.height;
    final schemeChanged = prev.colorSchemeWire != nextSelected.colorSchemeWire;
    _panels = built;
    _selectedPanel = nextSelected;

    if (dimsChanged) {
      _sourceHandle = null;
      _sourceHandleDims = null;
    }
    if (triggerRender && (dimsChanged || schemeChanged) && hasPhoto) {
      unawaited(_scheduleRender(immediate: true));
    } else {
      _safeNotify();
    }
  }

  Future<void> selectPanel(String panelId) async {
    if (_disposed) return;
    final next = _panels.where((p) => p.id == panelId).firstOrNull;
    if (next == null || next == _selectedPanel) return;
    final dimsChanged =
        _selectedPanel.width != next.width ||
        _selectedPanel.height != next.height;
    _selectedPanel = next;
    _sendError = null;
    if (dimsChanged) {
      _sourceHandle = null;
      _sourceHandleDims = null;
    }
    if (hasPhoto) {
      await _scheduleRender(immediate: true);
    } else {
      _safeNotify();
    }
  }

  Future<void> pickPhoto() async {
    final intake = _intake;
    if (_disposed || intake == null) return;
    await intake.pickSingle();
    if (_disposed) return;
    final bytes = intake.selectedBytes;
    if (bytes != null && bytes.isNotEmpty) await setEncodedPhoto(bytes);
  }

  Future<void> setEncodedPhoto(Uint8List bytes) async {
    if (_disposed || bytes.isEmpty) return;
    _encodedBytes = bytes;
    _sourceHandle = null;
    _sourceHandleDims = null;
    _sendError = null;
    _sendStatusMessage = null;
    await _scheduleRender(immediate: true);
  }

  Future<void> selectMethod(String methodId) async {
    if (_disposed || methodId == _methodId) return;
    _methodId = methodId;
    await _scheduleRender(immediate: true);
  }

  Future<void> updateParams(
    frb_lab.DitherLabParams next, {
    bool immediate = false,
  }) async {
    if (_disposed || next == _params) return;
    _params = next;
    await _scheduleRender(immediate: immediate);
  }

  Future<void> resetParams() =>
      updateParams(kDefaultDitherLabParams, immediate: true);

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

  Future<void> _scheduleRender({required bool immediate}) async {
    if (_disposed) return;
    _debounceTimer?.cancel();
    _debounceTimer = null;
    if (!hasPhoto || _methodId.isEmpty) {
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

  Future<void> _dispatchRender(BigInt requestGen) async {
    if (_disposed || requestGen != _generation) return;
    final bytes = _encodedBytes;
    if (bytes == null || bytes.isEmpty || _methodId.isEmpty) return;

    final panel = _selectedPanel;
    final usableHandle =
        (_sourceHandle != null &&
            _sourceHandleDims == (panel.width, panel.height))
        ? _sourceHandle
        : null;

    Future<frb_lab.DitherLabRenderResponse> run({
      BigInt? handle,
      Uint8List? encoded,
    }) => _renderLab(
      buildDitherLabRenderRequest(
        generation: requestGen,
        panel: panel,
        methodId: _methodId,
        params: _params,
        sourceHandle: handle,
        encodedBytes: encoded,
      ),
    );

    try {
      frb_lab.DitherLabRenderResponse response;
      if (usableHandle != null) {
        try {
          response = await run(handle: usableHandle);
        } catch (_) {
          if (_sourceHandle == usableHandle) {
            _sourceHandle = null;
            _sourceHandleDims = null;
          }
          response = await run(encoded: bytes);
        }
      } else {
        response = await run(encoded: bytes);
      }
      debugPrint(
        '[dither-lab] method=${response.methodId} renderMs=${response.elapsedMs}',
      );
      if (_disposed || response.generation != _generation) return;
      _applyRenderResponse(response);
    } catch (err) {
      if (_disposed || requestGen != _generation) return;
      _isRendering = false;
      _renderError = err.toString();
      _safeNotify();
    }
  }

  void _applyRenderResponse(frb_lab.DitherLabRenderResponse response) {
    if (response.sourceHandle != null &&
        _selectedPanel.width == response.width &&
        _selectedPanel.height == response.height) {
      _sourceHandle = response.sourceHandle;
      _sourceHandleDims = (response.width, response.height);
    }
    _elapsedMs = response.elapsedMs;
    _paletteId = response.paletteId;
    _paletteMeasured = response.paletteMeasured;
    _notes = response.notes;
    _fingerprintHex = response.fingerprintHex;
    _isRendering = false;
    _renderError = null;
    _previewSlot.update(
      pixels: response.previewRgba,
      width: response.width,
      height: response.height,
      generation: response.generation,
      currentSourceGeneration: () => _generation,
    );
    final srcRgba = response.sourceRgba;
    if (srcRgba != null && srcRgba.isNotEmpty) {
      _sourceDecodeGen = _sourceDecodeGen + BigInt.one;
      final decodeGen = _sourceDecodeGen;
      _sourceSlot.update(
        pixels: srcRgba,
        width: response.width,
        height: response.height,
        generation: decodeGen,
        currentSourceGeneration: () => _sourceDecodeGen,
      );
    }
    _safeNotify();
  }

  Future<frb_ble.TransferSessionReport?> sendToSelectedPanel() async {
    if (_disposed || _isSending) return null;
    final bytes = _encodedBytes;
    if (bytes == null || bytes.isEmpty) {
      return _failSend('Pick a photo before sending to a panel.');
    }
    final panel = _selectedPanel;
    final deviceKey = panel.deviceKey;
    if (deviceKey == null || panel.isOfflineFallback) {
      return _failSend(
        'No panel selected or reachable. Discover a panel on the Studio tab first.',
      );
    }

    _isSending = true;
    _sendError = null;
    _sendStatusMessage = 'Sending to ${panel.name}…';
    _safeNotify();

    try {
      final report = await _ble.sendTestPattern(
        deviceKeyOverride: deviceKey,
        refreshMode: 'full',
        colorSchemeWire: panel.colorSchemeWire,
        encodedImage: bytes,
        rotationDeg: 0,
        fitMode: 'cover',
        contrast: _params.contrast,
        autoContrast: _params.autoContrast,
        trigger: 'dither_lab',
        labMethod: _methodId,
        labParams: _params,
      );
      if (_disposed) return report;
      _lastSendReport = report;
      if (report == null) {
        _failSend('Panel ${panel.name} is not reachable.');
      } else if (report.outcome == 'completed') {
        _sendError = null;
        _sendStatusMessage =
            'Sent ${selectedMethodInfo?.name ?? _methodId} to ${panel.name}.';
      } else {
        _failSend(report.error ?? 'Upload ${report.outcome}.');
      }
      return report;
    } catch (err) {
      if (!_disposed) _failSend(err.toString());
      return null;
    } finally {
      _isSending = false;
      _safeNotify();
    }
  }

  frb_ble.TransferSessionReport? _failSend(String message) {
    _sendError = message;
    _sendStatusMessage = null;
    _safeNotify();
    return null;
  }

  void _safeNotify() {
    if (!_disposed) notifyListeners();
  }

  @override
  void dispose() {
    if (_disposed) return;
    _disposed = true;
    _debounceTimer?.cancel();
    _debounceTimer = null;
    _ble.removeListener(_onBleChanged);
    _previewSlot.dispose();
    _sourceSlot.dispose();
    super.dispose();
  }
}
