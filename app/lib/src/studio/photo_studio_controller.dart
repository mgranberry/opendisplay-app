// ignore_for_file: prefer_initializing_formals
import 'dart:async';
import 'dart:ui' as ui;

import 'package:flutter/foundation.dart';

import '../bridge/studio_bridge.dart';
import '../mock/studio_mocks.dart';
import '../rust/api.dart' as frb;
import '../shell/preview_image_cache.dart';
import '../widgets/dither_loupe_controller.dart';
import 'photo_studio_models.dart';
import 'photo_studio_samples.dart';
import 'smart_crop_bridge.dart';
import 'smart_crop_controller.dart';
import 'smart_crop_models.dart';

export 'photo_studio_models.dart';
export 'photo_studio_samples.dart';

/// Single authoritative owner for the Photo Studio workbench (`OD-130`).
///
/// Composes [SmartCropController] (`OD-56`) and [DitherLoupeController] (`OD-48`)
/// backed by real Rust `od-bridge` rendering and smart-crop FRB APIs, debounces
/// rapid slider/dial edits (~50 ms) with monotonic stale-render cancellation,
/// renders live mini-dithered algorithm thumbnails, and delegates tag sends &
/// preset saves through injected callbacks.
class PhotoStudioController extends ChangeNotifier {
  PhotoStudioController({
    List<PhotoStudioPanelOption>? panels,
    List<PhotoStudioSampleAsset>? sampleAssets,
    PhotoStudioAdjustments initialAdjustments = const PhotoStudioAdjustments(),
    String initialAlgorithm = 'floyd_steinberg',
    bool initialSplitComparison = false,
    Duration debounce = const Duration(milliseconds: 50),
    StudioBridge? bridge,
    SmartCropBridge? cropBridge,
    RgbaPreviewRenderer? renderRgba,
    RgbaPreviewDecoder? imageDecoder,
    this.onSendToTag,
    this.onSavePreset,
    this.onImportPhoto,
    this.onBrowseGallery,
    this.onShowAllGallery,
    bool autoLoadInitialSample = true,
  }) : _panels = (panels != null && panels.isNotEmpty)
           ? List<PhotoStudioPanelOption>.unmodifiable(panels)
           : List<PhotoStudioPanelOption>.unmodifiable(
               kMockTags.map(PhotoStudioPanelOption.fromMock),
             ),
       _sampleAssets = (sampleAssets != null && sampleAssets.isNotEmpty)
           ? List<PhotoStudioSampleAsset>.unmodifiable(sampleAssets)
           : List<PhotoStudioSampleAsset>.unmodifiable(
               buildDefaultStudioSampleAssets(),
             ),
       _adjustments = initialAdjustments,
       _debounce = debounce,
       _cropBridge = cropBridge ?? const RustSmartCropBridge(),
       _renderRgba =
           renderRgba ??
           (bridge != null
               ? bridge.renderPreviewRgba
               : _defaultRustRenderRgba),
       _imageDecoder = imageDecoder ?? _defaultRgbaDecode {
    final active = _panels.first;
    _selectedPanelId = active.id;
    _palette = PhotoStudioColorPalette.fromColorSchemeWire(
      active.colorSchemeWire,
    );
    _renderProfile = active.effectiveRenderProfile;
    _selectedSampleId = _sampleAssets.first.id;

    final initialLoupeParams = _adjustments.toDitherLoupeParams(
      algorithm: initialAlgorithm,
      rotationDeg: 0,
      fitMode: SmartCropFitMode.cover.wireName,
    );

    smartCrop = SmartCropController(
      initialDevice: active.toSmartCropTarget(
        colorSchemeOverride: _palette.colorSchemeWire,
      ),
      algorithm: initialAlgorithm,
      exposure: initialLoupeParams.exposure,
      contrast: initialLoupeParams.contrast,
      saturation: initialLoupeParams.saturation,
      toneMapKnee: initialLoupeParams.toneMapKnee,
      cropBridge: _cropBridge,
      renderRgba: _renderRgba,
      imageDecoder: _imageDecoder,
    );

    loupe = DitherLoupeController(
      panelWidth: active.width,
      panelHeight: active.height,
      colorSchemeWire: _palette.colorSchemeWire,
      paletteName: active.paletteName,
      initialParams: initialLoupeParams,
      initialSplitComparison: initialSplitComparison,
      debounce: _debounce,
      renderRgba: _renderRgba,
      imageDecoder: _imageDecoder,
    );

    for (final spec in kPhotoStudioAlgorithmCards) {
      _algoThumbSlots[spec.id] = PreviewImageSlot(
        onUpdated: _safeNotify,
        decoder: _imageDecoder,
      );
    }

    smartCrop.addListener(_onSmartCropChanged);
    loupe.addListener(_onLoupeChanged);

    if (autoLoadInitialSample && _sampleAssets.isNotEmpty) {
      unawaited(selectSampleAsset(_sampleAssets.first.id));
    }
  }

  static Future<frb.PreviewResponse> _defaultRustRenderRgba(
    frb.PreviewRequest req,
  ) async {
    await ensureRustLibInitialized();
    return frb.renderPreviewRgba(req: req);
  }

  static void _defaultRgbaDecode(
    Uint8List pixels,
    int width,
    int height,
    void Function(ui.Image image) onDecoded,
  ) {
    ui.decodeImageFromPixels(
      pixels,
      width,
      height,
      ui.PixelFormat.rgba8888,
      onDecoded,
    );
  }

  static const int _thumbWidth = 64;
  static const int _thumbHeight = 48;

  final List<PhotoStudioPanelOption> _panels;
  final List<PhotoStudioSampleAsset> _sampleAssets;
  final Duration _debounce;
  final SmartCropBridge _cropBridge;
  final RgbaPreviewRenderer _renderRgba;
  final RgbaPreviewDecoder _imageDecoder;

  final PhotoStudioSendCallback? onSendToTag;
  final PhotoStudioSavePresetCallback? onSavePreset;
  final VoidCallback? onImportPhoto;
  final VoidCallback? onBrowseGallery;
  final VoidCallback? onShowAllGallery;

  late final SmartCropController smartCrop;
  late final DitherLoupeController loupe;

  final Map<String, PreviewImageSlot> _algoThumbSlots = {};
  final Map<String, BigInt> _algoThumbGens = {};
  BigInt _thumbBatchGeneration = BigInt.zero;

  PhotoStudioMobileStep _mobileStep = PhotoStudioMobileStep.selectAndRotate;
  late String _selectedPanelId;
  late PhotoStudioColorPalette _palette;
  late String _renderProfile;
  late String _selectedSampleId;
  PhotoStudioAdjustments _adjustments;

  bool _overlaySectionExpanded = true;
  bool _overlayHeaderEnabled = false;
  bool _sending = false;
  String? _lastSendSummary;
  String? _sendError;
  String? _lastPresetSaved;

  Timer? _dialDebounceTimer;
  Timer? _cropSyncTimer;
  int _cropSyncGeneration = 0;
  int _lastSyncedCropFrameGen = -1;
  double _pendingDialAngleDeg = 0.0;
  bool _hasPendingDialAngle = false;
  bool _disposed = false;

  bool get isDisposed => _disposed;
  Duration get debounce => _debounce;
  List<PhotoStudioPanelOption> get panels => _panels;
  List<PhotoStudioSampleAsset> get sampleAssets => _sampleAssets;

  PhotoStudioMobileStep get mobileStep => _mobileStep;
  PhotoStudioPanelOption get selectedPanel => _panels.firstWhere(
    (p) => p.id == _selectedPanelId,
    orElse: () => _panels.first,
  );
  PhotoStudioColorPalette get palette => _palette;
  String get renderProfile => _renderProfile;
  String get selectedSampleId => _selectedSampleId;
  PhotoStudioSampleAsset get selectedSample => _sampleAssets.firstWhere(
    (s) => s.id == _selectedSampleId,
    orElse: () => _sampleAssets.first,
  );
  PhotoStudioAdjustments get adjustments => _adjustments;
  String get selectedAlgorithm => loupe.params.algorithm;
  bool get autoContrast => loupe.params.autoContrast;
  PhotoStudioMobileDitherPreset get mobileDitherPreset =>
      PhotoStudioMobileDitherPreset.fromAlgorithm(selectedAlgorithm);

  double get displayedRotationDeg =>
      _hasPendingDialAngle ? _pendingDialAngleDeg : smartCrop.transform.rotationDeg;

  bool get overlaySectionExpanded => _overlaySectionExpanded;
  bool get overlayHeaderEnabled => _overlayHeaderEnabled;
  bool get isSending => _sending;
  String? get lastSendSummary => _lastSendSummary;
  String? get sendError => _sendError;
  String? get lastPresetSaved => _lastPresetSaved;

  String get defaultPresetName => _palette == PhotoStudioColorPalette.redAndBlack
      ? 'Family Red-Black'
      : _palette == PhotoStudioColorPalette.classicBw
      ? 'Classic Crisp Mono'
      : 'Full Color Gallery';

  PhotoStudioAlgorithmCardSpec get selectedAlgorithmSpec =>
      kPhotoStudioAlgorithmCards.firstWhere(
        (c) => c.id == selectedAlgorithm,
        orElse: () => kPhotoStudioAlgorithmCards.first,
      );

  ui.Image? algorithmThumbnail(String algorithmId) =>
      _algoThumbSlots[algorithmId]?.image;

  void _onSmartCropChanged() {
    if (_disposed) return;
    final frame = smartCrop.renderedFrame;
    if (frame != null && frame.generation != _lastSyncedCropFrameGen) {
      _lastSyncedCropFrameGen = frame.generation;
      _scheduleCropToLoupeSync(frame, immediate: false);
    }
    _safeNotify();
  }

  void _onLoupeChanged() {
    if (_disposed) return;
    _safeNotify();
  }

  void setMobileStep(PhotoStudioMobileStep step) {
    if (_disposed || _mobileStep == step) return;
    _mobileStep = step;
    _safeNotify();
  }

  void goToEpaperFilterStep() => setMobileStep(PhotoStudioMobileStep.epaperFilter);

  void goToSelectAndRotateStep() =>
      setMobileStep(PhotoStudioMobileStep.selectAndRotate);

  Future<void> selectSampleAsset(String sampleId) async {
    if (_disposed) return;
    final asset = _sampleAssets.firstWhere(
      (s) => s.id == sampleId,
      orElse: () => _sampleAssets.first,
    );
    _selectedSampleId = asset.id;
    _lastSendSummary = null;
    _sendError = null;
    _safeNotify();

    await loadSourceRgba(
      width: asset.width,
      height: asset.height,
      rgba: asset.rgba,
    );
  }

  Future<void> loadSourceRgba({
    required int width,
    required int height,
    required Uint8List rgba,
    int exifOrientation = 1,
  }) async {
    if (_disposed) return;
    await smartCrop.loadSourceRgba(
      width: width,
      height: height,
      rgba: rgba,
      exifOrientation: exifOrientation,
    );
    final frame = smartCrop.renderedFrame;
    if (frame != null) {
      _lastSyncedCropFrameGen = frame.generation;
      await _syncFrameToLoupeNow(frame);
    }
  }

  Future<void> selectPanel(String panelId) async {
    if (_disposed || _selectedPanelId == panelId) return;
    final next = _panels.firstWhere(
      (p) => p.id == panelId,
      orElse: () => _panels.first,
    );
    _selectedPanelId = next.id;
    _palette = PhotoStudioColorPalette.fromColorSchemeWire(next.colorSchemeWire);
    _renderProfile = next.effectiveRenderProfile;
    _safeNotify();

    await smartCrop.setTargetDevice(
      next.toSmartCropTarget(colorSchemeOverride: _palette.colorSchemeWire),
    );
    final frame = smartCrop.renderedFrame;
    if (frame != null) {
      _lastSyncedCropFrameGen = frame.generation;
      await _syncFrameToLoupeNow(frame);
    } else {
      await loupe.setTarget(
        panelWidth: next.width,
        panelHeight: next.height,
        colorSchemeWire: _palette.colorSchemeWire,
        paletteName: next.paletteName,
      );
    }
  }

  Future<void> setPalette(PhotoStudioColorPalette nextPalette) async {
    if (_disposed || _palette == nextPalette) return;
    _palette = nextPalette;
    _safeNotify();

    final panel = selectedPanel;
    await smartCrop.setTargetDevice(
      panel.toSmartCropTarget(colorSchemeOverride: _palette.colorSchemeWire),
    );
    final frame = smartCrop.renderedFrame;
    if (frame != null) {
      _lastSyncedCropFrameGen = frame.generation;
      await _syncFrameToLoupeNow(frame);
    } else {
      await loupe.setTarget(
        panelWidth: panel.width,
        panelHeight: panel.height,
        colorSchemeWire: _palette.colorSchemeWire,
        paletteName: panel.paletteName,
      );
    }
  }

  void setRenderProfile(String profile) {
    if (_disposed || _renderProfile == profile) return;
    _renderProfile = profile;
    if (profile.contains('Mono')) {
      unawaited(setPalette(PhotoStudioColorPalette.classicBw));
    } else if (profile.contains('Spectra')) {
      unawaited(setPalette(PhotoStudioColorPalette.fullColor));
    } else {
      unawaited(setPalette(PhotoStudioColorPalette.redAndBlack));
    }
    _safeNotify();
  }

  void setRadialRotationDebounced(double degrees) {
    if (_disposed) return;
    final clamped = degrees.clamp(
      SmartCropTransformState.minRotationDeg,
      SmartCropTransformState.maxRotationDeg,
    );
    _pendingDialAngleDeg = clamped;
    _hasPendingDialAngle = true;
    _dialDebounceTimer?.cancel();
    _safeNotify();

    if (_debounce <= Duration.zero) {
      _hasPendingDialAngle = false;
      unawaited(smartCrop.setRotationDeg(clamped));
      return;
    }

    _dialDebounceTimer = Timer(_debounce, () {
      if (_disposed) return;
      final target = _pendingDialAngleDeg;
      _hasPendingDialAngle = false;
      unawaited(smartCrop.setRotationDeg(target));
    });
  }

  Future<void> rotateBy90({bool clockwise = true}) async {
    _dialDebounceTimer?.cancel();
    _hasPendingDialAngle = false;
    await smartCrop.rotateBy90(clockwise: clockwise);
  }

  Future<void> rotate180() async {
    _dialDebounceTimer?.cancel();
    _hasPendingDialAngle = false;
    await smartCrop.rotate180();
  }

  Future<void> straighten() async {
    _dialDebounceTimer?.cancel();
    _hasPendingDialAngle = false;
    await smartCrop.straighten();
  }

  Future<void> updateAdjustments(
    PhotoStudioAdjustments next, {
    bool immediate = false,
  }) async {
    if (_disposed || next == _adjustments) return;
    _adjustments = next;
    _safeNotify();

    final params = _adjustments.toDitherLoupeParams(
      algorithm: selectedAlgorithm,
      rotationDeg: smartCrop.transform.rotationDeg.round(),
      fitMode: smartCrop.transform.fitMode.wireName,
      autoContrast: loupe.params.autoContrast,
    );
    await loupe.updateParams(params, immediate: immediate);
    unawaited(_scheduleThumbnailRefresh());
  }

  Future<void> setAutoContrast(bool enabled) async {
    if (_disposed || loupe.params.autoContrast == enabled) return;
    await loupe.setAutoContrast(enabled);
    unawaited(_scheduleThumbnailRefresh());
    _safeNotify();
  }

  Future<void> setContrastPct(int pct) =>
      updateAdjustments(_adjustments.copyWith(contrastPct: pct));

  Future<void> setGammaMidtones(double gamma) =>
      updateAdjustments(_adjustments.copyWith(gammaMidtones: gamma));

  Future<void> setLightnessPct(int pct) {
    final gamma = 0.5 + (pct.clamp(0, 100) / 100.0) * 1.5;
    return setGammaMidtones(gamma);
  }

  Future<void> setShadowBoostPct(int pct) =>
      updateAdjustments(_adjustments.copyWith(shadowBoostPct: pct));

  Future<void> setDetailSharpeningPct(int pct) => setShadowBoostPct(pct);

  Future<void> setBlackLevelClipPct(int pct) =>
      updateAdjustments(_adjustments.copyWith(blackLevelClipPct: pct));

  Future<void> setRedAccentPct(int pct) =>
      updateAdjustments(_adjustments.copyWith(redAccentPct: pct));

  Future<void> setAlgorithm(String algorithmId) async {
    if (_disposed || selectedAlgorithm == algorithmId) return;
    await loupe.setAlgorithm(algorithmId);
    _safeNotify();
  }

  Future<void> setMobileDitherPreset(PhotoStudioMobileDitherPreset preset) =>
      setAlgorithm(preset.algorithmId);

  void setSplitComparisonEnabled(bool enabled) {
    if (_disposed) return;
    loupe.setSplitComparisonEnabled(enabled);
  }

  void setOverlaySectionExpanded(bool expanded) {
    if (_disposed || _overlaySectionExpanded == expanded) return;
    _overlaySectionExpanded = expanded;
    _safeNotify();
  }

  void setOverlayHeaderEnabled(bool enabled) {
    if (_disposed || _overlayHeaderEnabled == enabled) return;
    _overlayHeaderEnabled = enabled;
    _safeNotify();
  }

  Future<PhotoStudioSendResult?> sendToTag() async {
    if (_disposed || _sending) return null;
    _sending = true;
    _sendError = null;
    _lastSendSummary = null;
    _safeNotify();

    final panel = selectedPanel;
    final req = PhotoStudioSendRequest(
      panel: panel,
      palette: _palette,
      algorithm: selectedAlgorithm,
      adjustments: _adjustments,
      overlayHeaderEnabled: _overlayHeaderEnabled,
      renderedFrame: smartCrop.renderedFrame,
      loupeResponse: loupe.latestResponse,
      galleryOverrides: _adjustments.toGalleryOverrides(
        algorithm: selectedAlgorithm,
        transform: smartCrop.transform,
      ),
    );

    try {
      final result = onSendToTag != null
          ? await onSendToTag!(req)
          : PhotoStudioSendResult(
              summaryMessage:
                  'Queued ${panel.width}×${panel.height} ${_palette.shortLabel} render for ${panel.name}',
            );
      if (_disposed) return null;
      _sending = false;
      _lastSendSummary = result.summaryMessage;
      _safeNotify();
      return result;
    } catch (err) {
      if (_disposed) return null;
      _sending = false;
      _sendError = err.toString();
      _safeNotify();
      return null;
    }
  }

  Future<void> savePreset({String? name}) async {
    if (_disposed) return;
    final presetName = name ?? defaultPresetName;
    final req = PhotoStudioSavePresetRequest(
      presetName: presetName,
      panel: selectedPanel,
      palette: _palette,
      algorithm: selectedAlgorithm,
      adjustments: _adjustments,
      galleryOverrides: _adjustments.toGalleryOverrides(
        algorithm: selectedAlgorithm,
        transform: smartCrop.transform,
      ),
    );
    if (onSavePreset != null) {
      await onSavePreset!(req);
    }
    if (_disposed) return;
    _lastPresetSaved = presetName;
    _safeNotify();
  }

  void _scheduleCropToLoupeSync(
    SmartCropRenderedFrame frame, {
    required bool immediate,
  }) {
    _cropSyncTimer?.cancel();
    _cropSyncGeneration += 1;
    final syncGen = _cropSyncGeneration;

    if (immediate || _debounce <= Duration.zero) {
      unawaited(_syncFrameToLoupeNow(frame));
      return;
    }

    _cropSyncTimer = Timer(_debounce, () {
      if (_disposed || syncGen != _cropSyncGeneration) return;
      unawaited(_syncFrameToLoupeNow(frame));
    });
  }

  Future<void> _syncFrameToLoupeNow(SmartCropRenderedFrame frame) async {
    if (_disposed) return;
    final panel = selectedPanel;
    await loupe.setSourceRgba(
      frame.croppedRgba,
      width: frame.width,
      height: frame.height,
      colorSchemeWire: _palette.colorSchemeWire,
      paletteName: panel.paletteName,
    );
    unawaited(_scheduleThumbnailRefresh());
  }

  Future<void> _scheduleThumbnailRefresh() async {
    if (_disposed) return;
    final frame = smartCrop.renderedFrame;
    if (frame == null) return;

    _thumbBatchGeneration = _thumbBatchGeneration + BigInt.one;
    final batchGen = _thumbBatchGeneration;
    final Uint8List thumbRgba;
    try {
      thumbRgba = await _cropBridge.cropAndResizeToExactPanel(
        srcWidth: frame.width,
        srcHeight: frame.height,
        srcRgba: frame.croppedRgba,
        cropRect: SmartCropRect.full,
        fitMode: SmartCropFitMode.stretch,
        targetWidth: _thumbWidth,
        targetHeight: _thumbHeight,
      );
    } catch (_) {
      return;
    }
    if (_disposed || batchGen != _thumbBatchGeneration) return;

    final params = _adjustments.toDitherLoupeParams(
      algorithm: selectedAlgorithm,
      rotationDeg: 0,
      fitMode: 'cover',
      autoContrast: loupe.params.autoContrast,
    );
    final panel = selectedPanel;

    for (final spec in kPhotoStudioAlgorithmCards) {
      _algoThumbGens[spec.id] = batchGen;
      unawaited(
        _renderAlgorithmThumbnail(
          algorithmId: spec.id,
          batchGen: batchGen,
          thumbRgba: thumbRgba,
          colorSchemeWire: _palette.colorSchemeWire,
          paletteName: panel.paletteName,
          params: params,
        ),
      );
    }
  }

  Future<void> _renderAlgorithmThumbnail({
    required String algorithmId,
    required BigInt batchGen,
    required Uint8List thumbRgba,
    required int colorSchemeWire,
    required String? paletteName,
    required DitherLoupeParams params,
  }) async {
    try {
      final resp = await _renderRgba(
        frb.PreviewRequest(
          generation: batchGen,
          width: _thumbWidth,
          height: _thumbHeight,
          rgba: thumbRgba,
          colorSchemeWire: colorSchemeWire,
          paletteName: paletteName,
          algorithm: algorithmId,
          contrast: params.contrast,
          exposure: params.exposure,
          saturation: params.saturation,
          autoContrast: params.autoContrast,
          toneMapKnee: params.toneMapKnee,
          refineDithering: false,
        ),
      );
      if (_disposed || _algoThumbGens[algorithmId] != batchGen) return;
      _algoThumbSlots[algorithmId]?.update(
        pixels: resp.previewRgba,
        width: resp.width,
        height: resp.height,
        generation: batchGen,
        currentSourceGeneration: () => _algoThumbGens[algorithmId] ?? BigInt.zero,
      );
    } catch (_) {
      // Non-fatal: explorer cards fall back to warm paper placeholder.
    }
  }

  void _safeNotify() {
    if (!_disposed) {
      notifyListeners();
    }
  }

  @override
  void dispose() {
    if (_disposed) return;
    _disposed = true;
    _dialDebounceTimer?.cancel();
    _cropSyncTimer?.cancel();
    smartCrop.removeListener(_onSmartCropChanged);
    loupe.removeListener(_onLoupeChanged);
    for (final slot in _algoThumbSlots.values) {
      slot.dispose();
    }
    _algoThumbSlots.clear();
    smartCrop.dispose();
    loupe.dispose();
    super.dispose();
  }
}
