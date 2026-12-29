// ignore_for_file: prefer_initializing_formals
import 'dart:async';
import 'dart:ui' as ui;

import 'package:flutter/foundation.dart';
import 'package:flutter/widgets.dart';

import '../bridge/studio_bridge.dart';
import '../rust/api.dart' as frb;
import '../shell/preview_image_cache.dart';
import 'error_formatter.dart';

/// Descriptor for one dithering kernel exposed in the Studio loupe explorer.
@immutable
class DitherAlgorithmOption {
  const DitherAlgorithmOption({
    required this.id,
    required this.title,
    required this.description,
  });

  /// Canonical `od-photo` snake_case identifier.
  final String id;
  final String title;
  final String description;
}

/// Ordered catalog of dithering kernels matching the OpenDisplay Studio visual
/// reference and `od_photo::DitherAlgorithm`.
const List<DitherAlgorithmOption> kDitherAlgorithmCatalog = [
  DitherAlgorithmOption(
    id: 'floyd_steinberg',
    title: 'Floyd-Steinberg (Balanced)',
    description: 'Default smooth error diffusion, natural gradients',
  ),
  DitherAlgorithmOption(
    id: 'atkinson',
    title: 'Atkinson (High Contrast)',
    description: 'Sharp details, clean edges, great for text & lines',
  ),
  DitherAlgorithmOption(
    id: 'ordered',
    title: 'Bayer 4×4 Ordered',
    description: 'Retro halftone pattern, fast transfer, high legibility',
  ),
  DitherAlgorithmOption(
    id: 'stucki',
    title: 'Stucki (Ultra Smooth)',
    description: 'Reduced grain, best for portrait faces',
  ),
  DitherAlgorithmOption(
    id: 'burkes',
    title: 'Burkes (Fast Diffusion)',
    description: 'Crisp two-row diffusion with low banding',
  ),
  DitherAlgorithmOption(
    id: 'dizzy',
    title: 'Dizzy (Organic Grain)',
    description: 'Organic perceptual dispersion for e-paper photos',
  ),
  DitherAlgorithmOption(
    id: 'none',
    title: 'Threshold (Sharp 1-Bit)',
    description: 'Pure hard quantization, zero diffusion grain',
  ),
];

/// Preset zoom stops offered in the `100% (Fit)` dropdown.
const List<double> kLoupeZoomPresets = [1.0, 1.5, 2.0, 4.0, 8.0];

/// Immutable snapshot of the 5 Rust-bound dither parameters plus framing.
@immutable
class DitherLoupeParams {
  const DitherLoupeParams({
    this.exposure = 1.0,
    this.contrast = 1.0,
    this.saturation = 1.0,
    this.toneMapKnee = 0.0,
    this.algorithm = 'floyd_steinberg',
    this.autoContrast = false,
    this.rotationDeg = 0,
    this.fitMode = 'cover',
  });

  static const double minExposure = 0.5;
  static const double maxExposure = 1.5;
  static const double minContrast = 0.5;
  static const double maxContrast = 2.0;
  static const double minSaturation = 0.0;
  static const double maxSaturation = 2.0;
  static const double minToneMapKnee = 0.0;
  static const double maxToneMapKnee = 1.0;

  final double exposure;
  final double contrast;
  final double saturation;
  final double toneMapKnee;
  final String algorithm;
  final bool autoContrast;
  final int rotationDeg;
  final String fitMode;

  bool get isNeutralTone =>
      (exposure - 1.0).abs() < 0.001 &&
      (contrast - 1.0).abs() < 0.001 &&
      (saturation - 1.0).abs() < 0.001 &&
      toneMapKnee.abs() < 0.001 &&
      !autoContrast;

  DitherLoupeParams copyWith({
    double? exposure,
    double? contrast,
    double? saturation,
    double? toneMapKnee,
    String? algorithm,
    bool? autoContrast,
    int? rotationDeg,
    String? fitMode,
  }) {
    return DitherLoupeParams(
      exposure: (exposure ?? this.exposure).clamp(minExposure, maxExposure),
      contrast: (contrast ?? this.contrast).clamp(minContrast, maxContrast),
      saturation: (saturation ?? this.saturation).clamp(
        minSaturation,
        maxSaturation,
      ),
      toneMapKnee: (toneMapKnee ?? this.toneMapKnee).clamp(
        minToneMapKnee,
        maxToneMapKnee,
      ),
      algorithm: algorithm ?? this.algorithm,
      autoContrast: autoContrast ?? this.autoContrast,
      rotationDeg: rotationDeg ?? this.rotationDeg,
      fitMode: fitMode ?? this.fitMode,
    );
  }

  @override
  bool operator ==(Object other) =>
      identical(this, other) ||
      other is DitherLoupeParams &&
          runtimeType == other.runtimeType &&
          exposure == other.exposure &&
          contrast == other.contrast &&
          saturation == other.saturation &&
          toneMapKnee == other.toneMapKnee &&
          algorithm == other.algorithm &&
          autoContrast == other.autoContrast &&
          rotationDeg == other.rotationDeg &&
          fitMode == other.fitMode;

  @override
  int get hashCode => Object.hash(
    exposure,
    contrast,
    saturation,
    toneMapKnee,
    algorithm,
    autoContrast,
    rotationDeg,
    fitMode,
  );
}

typedef RgbaPreviewRenderer =
    Future<frb.PreviewResponse> Function(frb.PreviewRequest req);
typedef EncodedPreviewRenderer =
    Future<frb.PreviewResponse> Function(frb.EncodedPreviewRequest req);

/// Single authoritative owner for the split-curtain dither loupe (`OD-48`):
/// - Owns the 5 Rust-bound dither parameters (`exposure`, `contrast`,
///   `saturation`, `toneMapKnee`, `algorithm`).
/// - Owns the synchronized viewport transform (`TransformationController`),
///   `splitComparisonEnabled` toggle, and `curtainPosition` (`0.0..=1.0`).
/// - Schedules Rust preview renders behind a monotonic `generation` fence so
///   out-of-order stale responses and late GPU image decodes never overwrite
///   newer parameter selections.
class DitherLoupeController extends ChangeNotifier {
  DitherLoupeController({
    required int panelWidth,
    required int panelHeight,
    required int colorSchemeWire,
    String? paletteName,
    DitherLoupeParams initialParams = const DitherLoupeParams(),
    bool initialSplitComparison = true,
    double initialCurtainPosition = 0.5,
    Duration debounce = Duration.zero,
    Duration refineDelay = const Duration(milliseconds: 75),
    StudioBridge? bridge,
    RgbaPreviewRenderer? renderRgba,
    EncodedPreviewRenderer? renderEncoded,
    RgbaPreviewDecoder? imageDecoder,
    this.onParamsChanged,
  }) : _panelWidth = panelWidth,
       _panelHeight = panelHeight,
       _colorSchemeWire = colorSchemeWire,
       _paletteName = paletteName,
       _params = initialParams,
       _splitComparisonEnabled = initialSplitComparison,
       _curtainPosition = initialCurtainPosition.clamp(0.0, 1.0),
       _debounce = debounce,
       _refineDelay = refineDelay,
       _renderRgba =
           renderRgba ??
           (bridge != null
               ? bridge.renderPreviewRgba
               : _defaultRustRenderRgba),
       _renderEncoded = renderEncoded ?? _defaultRustRenderEncoded {
    final decoder = imageDecoder ?? _defaultRgbaDecode;
    _sourceSlot = PreviewImageSlot(onUpdated: _safeNotify, decoder: decoder);
    _ditheredSlot = PreviewImageSlot(onUpdated: _safeNotify, decoder: decoder);
  }

  static Future<frb.PreviewResponse> _defaultRustRenderRgba(
    frb.PreviewRequest req,
  ) async {
    await ensureRustLibInitialized();
    return frb.renderPreviewRgba(req: req);
  }

  static Future<frb.PreviewResponse> _defaultRustRenderEncoded(
    frb.EncodedPreviewRequest req,
  ) async {
    await ensureRustLibInitialized();
    return frb.renderPreviewEncoded(req: req);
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

  static const double minZoom = 1.0;
  static const double maxZoom = 8.0;
  static const int interactiveDbsMaxPasses = 2;

  static bool _isColorScheme(int wire) =>
      wire == 1 || wire == 2 || wire == 3 || wire == 4 || wire == 7;

  final Duration _debounce;
  final Duration _refineDelay;
  final RgbaPreviewRenderer _renderRgba;
  final EncodedPreviewRenderer _renderEncoded;
  final ValueChanged<DitherLoupeParams>? onParamsChanged;

  final TransformationController viewportTransform = TransformationController();
  late final PreviewImageSlot _sourceSlot;
  late final PreviewImageSlot _ditheredSlot;

  int _panelWidth;
  int _panelHeight;
  int _colorSchemeWire;
  String? _paletteName;

  DitherLoupeParams _params;
  bool _splitComparisonEnabled;
  double _curtainPosition;

  Uint8List? _sourceRgba;
  Uint8List? _encodedBytes;
  Uint8List? _cachedDecodedSourceRgba;
  (int, int, int, String)? _cachedDecodedKey;
  BigInt? _cachedSourceHandle;
  BigInt _sourceDecodeGen = BigInt.zero;

  BigInt _generation = BigInt.zero;
  BigInt? _appliedGeneration;
  int _staleResponsesDropped = 0;
  int _dispatchedRequests = 0;
  bool _previewBusy = false;
  bool _isRefining = false;
  bool _isRefined = false;
  String? _previewError;
  frb.PreviewResponse? _latestResponse;
  Timer? _debounceTimer;
  Timer? _refineTimer;
  bool _disposed = false;

  int get panelWidth => _panelWidth;
  int get panelHeight => _panelHeight;
  int get colorSchemeWire => _colorSchemeWire;
  String? get paletteName => _paletteName;

  DitherLoupeParams get params => _params;
  bool get splitComparisonEnabled => _splitComparisonEnabled;
  double get curtainPosition => _curtainPosition;

  double get zoomScale =>
      viewportTransform.value.getMaxScaleOnAxis().clamp(minZoom, maxZoom);

  Offset get panOffset =>
      Offset(viewportTransform.value.storage[12], viewportTransform.value.storage[13]);

  bool get isFitZoom =>
      (zoomScale - 1.0).abs() < 0.01 && panOffset.distance < 1.0;

  String get zoomLabel =>
      isFitZoom ? '100% (Fit)' : '${(zoomScale * 100).round()}%';

  BigInt get generation => _generation;
  BigInt? get appliedGeneration => _appliedGeneration;
  int get staleResponsesDropped => _staleResponsesDropped;
  int get dispatchedRequests => _dispatchedRequests;
  bool get previewBusy => _previewBusy;
  bool get isRefining => _isRefining;
  bool get isRefined => _isRefined;
  bool get supportsDbsRefinement => _isColorScheme(_colorSchemeWire);
  bool get hasCachedDecodedSource => _cachedDecodedSourceRgba != null;
  BigInt? get cachedSourceHandle => _cachedSourceHandle;
  String? get activePaletteId => _latestResponse?.paletteId;
  String? get previewError => _previewError;
  frb.PreviewResponse? get latestResponse => _latestResponse;

  (int, int, int, String) get _currentDecodeKey =>
      (_panelWidth, _panelHeight, _params.rotationDeg, _params.fitMode);

  Uint8List? get _usableCachedDecodedRgba =>
      (_cachedDecodedSourceRgba != null &&
          _cachedDecodedKey == _currentDecodeKey)
      ? _cachedDecodedSourceRgba
      : null;

  ui.Image? get sourceImage => _sourceSlot.image;
  ui.Image? get ditheredImage => _ditheredSlot.image;
  bool get hasSource => _sourceRgba != null || _encodedBytes != null;
  bool get isDisposed => _disposed;

  /// Sets a raw RGBA8888 source frame (`panelWidth * panelHeight * 4` bytes)
  /// and triggers a generation-fenced Rust dither render.
  Future<void> setSourceRgba(
    Uint8List rgba, {
    int? width,
    int? height,
    int? colorSchemeWire,
    String? paletteName,
  }) async {
    if (_disposed) return;
    if (width != null && width > 0) _panelWidth = width;
    if (height != null && height > 0) _panelHeight = height;
    if (colorSchemeWire != null) _colorSchemeWire = colorSchemeWire;
    if (paletteName != null) _paletteName = paletteName;

    _encodedBytes = null;
    _cachedDecodedSourceRgba = null;
    _cachedDecodedKey = null;
    _cachedSourceHandle = null;
    _sourceRgba = rgba;
    _sourceDecodeGen = _sourceDecodeGen + BigInt.one;
    final srcGen = _sourceDecodeGen;
    _sourceSlot.update(
      pixels: rgba,
      width: _panelWidth,
      height: _panelHeight,
      generation: srcGen,
      currentSourceGeneration: () => _sourceDecodeGen,
    );
    await _scheduleRender(immediate: true);
  }

  /// Sets encoded image bytes (`PNG`, `JPEG`, `WebP`, `BMP`) to be decoded,
  /// fitted, and dithered in Rust (`renderPreviewEncoded`), populating both
  /// the normalized source and dithered preview images in lockstep.
  Future<void> setEncodedSource(
    Uint8List encodedBytes, {
    int? width,
    int? height,
    int? colorSchemeWire,
    String? paletteName,
  }) async {
    if (_disposed) return;
    if (width != null && width > 0) _panelWidth = width;
    if (height != null && height > 0) _panelHeight = height;
    if (colorSchemeWire != null) _colorSchemeWire = colorSchemeWire;
    if (paletteName != null) _paletteName = paletteName;

    _sourceRgba = null;
    _cachedDecodedSourceRgba = null;
    _cachedDecodedKey = null;
    _cachedSourceHandle = null;
    _encodedBytes = encodedBytes;
    await _scheduleRender(immediate: true);
  }

  /// Updates the target panel dimensions or color scheme and re-renders.
  Future<void> setTarget({
    required int panelWidth,
    required int panelHeight,
    required int colorSchemeWire,
    String? paletteName,
  }) async {
    if (_disposed || panelWidth <= 0 || panelHeight <= 0) return;
    if (_panelWidth == panelWidth &&
        _panelHeight == panelHeight &&
        _colorSchemeWire == colorSchemeWire &&
        _paletteName == paletteName) {
      return;
    }
    final dimensionsChanged =
        _panelWidth != panelWidth || _panelHeight != panelHeight;
    _panelWidth = panelWidth;
    _panelHeight = panelHeight;
    _colorSchemeWire = colorSchemeWire;
    _paletteName = paletteName;
    if (dimensionsChanged) {
      _cachedDecodedSourceRgba = null;
      _cachedDecodedKey = null;
      _cachedSourceHandle = null;
    }
    if (hasSource) {
      await _scheduleRender(immediate: true);
    } else {
      _safeNotify();
    }
  }

  void setSplitComparisonEnabled(bool enabled) {
    if (_disposed || _splitComparisonEnabled == enabled) return;
    _splitComparisonEnabled = enabled;
    _safeNotify();
  }

  void setCurtainPosition(double fraction) {
    if (_disposed) return;
    final clamped = fraction.clamp(0.0, 1.0);
    if ((clamped - _curtainPosition).abs() < 1e-6) return;
    _curtainPosition = clamped;
    _safeNotify();
  }

  /// Clamps [matrix] to `[minZoom, maxZoom]` and keeps the image bounded
  /// inside [viewportSize] so both source and dithered layers stay locked.
  static Matrix4 clampViewportMatrix(Matrix4 matrix, Size viewportSize) {
    final scale = matrix.getMaxScaleOnAxis().clamp(minZoom, maxZoom);
    final rawTx = matrix.storage[12];
    final rawTy = matrix.storage[13];
    final minTx = viewportSize.width * (1.0 - scale);
    final minTy = viewportSize.height * (1.0 - scale);
    final tx = rawTx.clamp(minTx < 0 ? minTx : 0.0, 0.0);
    final ty = rawTy.clamp(minTy < 0 ? minTy : 0.0, 0.0);
    return Matrix4.identity()
      ..storage[0] = scale
      ..storage[5] = scale
      ..storage[12] = tx
      ..storage[13] = ty;
  }

  /// Applies a pinch/pan gesture delta around [focalPoint] in viewport space.
  void applyScalePan({
    required Matrix4 startMatrix,
    required double scaleFactor,
    required Offset startFocalPoint,
    required Offset currentFocalPoint,
    required Size viewportSize,
  }) {
    if (_disposed || viewportSize.isEmpty) return;
    final startScale = startMatrix.getMaxScaleOnAxis().clamp(minZoom, maxZoom);
    final startTx = startMatrix.storage[12];
    final startTy = startMatrix.storage[13];

    final nextScale = (startScale * scaleFactor).clamp(minZoom, maxZoom);
    // Keep the content pixel under startFocalPoint anchored at currentFocalPoint.
    final contentX = (startFocalPoint.dx - startTx) / startScale;
    final contentY = (startFocalPoint.dy - startTy) / startScale;
    final nextTx = currentFocalPoint.dx - contentX * nextScale;
    final nextTy = currentFocalPoint.dy - contentY * nextScale;

    final raw = Matrix4.identity()
      ..storage[0] = nextScale
      ..storage[5] = nextScale
      ..storage[12] = nextTx
      ..storage[13] = nextTy;

    viewportTransform.value = clampViewportMatrix(raw, viewportSize);
    _safeNotify();
  }

  /// Sets zoom to a preset stop (e.g. `1.0` for `100% (Fit)`, `2.0`, `4.0`)
  /// centered on [viewportSize].
  void setZoomPreset(double scale, {required Size viewportSize}) {
    if (_disposed) return;
    final clampedScale = scale.clamp(minZoom, maxZoom);
    if ((clampedScale - 1.0).abs() < 0.01 || viewportSize.isEmpty) {
      resetZoom();
      return;
    }
    final center = Offset(viewportSize.width / 2.0, viewportSize.height / 2.0);
    final current = viewportTransform.value;
    final currentScale = current.getMaxScaleOnAxis().clamp(minZoom, maxZoom);
    applyScalePan(
      startMatrix: current,
      scaleFactor: clampedScale / currentScale,
      startFocalPoint: center,
      currentFocalPoint: center,
      viewportSize: viewportSize,
    );
  }

  void resetZoom() {
    if (_disposed) return;
    viewportTransform.value = Matrix4.identity();
    _safeNotify();
  }

  Future<void> setExposure(double exposure) =>
      updateParams(_params.copyWith(exposure: exposure));

  Future<void> setContrast(double contrast) =>
      updateParams(_params.copyWith(contrast: contrast));

  Future<void> setSaturation(double saturation) =>
      updateParams(_params.copyWith(saturation: saturation));

  Future<void> setToneMapKnee(double toneMapKnee) =>
      updateParams(_params.copyWith(toneMapKnee: toneMapKnee));

  Future<void> setAlgorithm(String algorithm) =>
      updateParams(_params.copyWith(algorithm: algorithm), immediate: true);

  Future<void> setAutoContrast(bool enabled) =>
      updateParams(_params.copyWith(autoContrast: enabled), immediate: true);

  Future<void> resetToneAdjustments() => updateParams(
    _params.copyWith(
      exposure: 1.0,
      contrast: 1.0,
      saturation: 1.0,
      toneMapKnee: 0.0,
      autoContrast: false,
    ),
    immediate: true,
  );

  Future<void> updateParams(
    DitherLoupeParams next, {
    bool immediate = false,
  }) async {
    if (_disposed || next == _params) return;
    if (next.rotationDeg != _params.rotationDeg ||
        next.fitMode != _params.fitMode) {
      _cachedDecodedSourceRgba = null;
      _cachedDecodedKey = null;
      _cachedSourceHandle = null;
    }
    _params = next;
    onParamsChanged?.call(_params);
    await _scheduleRender(immediate: immediate);
  }

  Future<void> _scheduleRender({bool immediate = false}) async {
    if (_disposed) return;
    _debounceTimer?.cancel();
    _debounceTimer = null;
    _refineTimer?.cancel();
    _refineTimer = null;

    if (!hasSource) {
      _safeNotify();
      return;
    }

    final gen = _generation + BigInt.one;
    _generation = gen;
    _previewBusy = true;
    _isRefining = false;
    _isRefined = false;
    _previewError = null;
    _safeNotify();

    if (!immediate && _debounce > Duration.zero) {
      final completer = Completer<void>();
      _debounceTimer = Timer(_debounce, () async {
        if (_disposed || gen != _generation) {
          if (!completer.isCompleted) completer.complete();
          return;
        }
        await _dispatchRender(gen, isRefinePass: false);
        if (!completer.isCompleted) completer.complete();
      });
      return completer.future;
    }

    await _dispatchRender(gen, isRefinePass: false);
  }

  void _scheduleRefinePass(BigInt settledFromGen) {
    _refineTimer?.cancel();
    _refineTimer = null;
    if (_disposed ||
        !supportsDbsRefinement ||
        settledFromGen != _generation) {
      return;
    }
    _refineTimer = Timer(_refineDelay, () {
      _refineTimer = null;
      if (_disposed || settledFromGen != _generation) return;
      final refineGen = _generation + BigInt.one;
      _generation = refineGen;
      _isRefining = true;
      _safeNotify();
      unawaited(_dispatchRender(refineGen, isRefinePass: true));
    });
  }

  Future<void> _dispatchRender(
    BigInt requestGen, {
    required bool isRefinePass,
  }) async {
    if (_disposed || requestGen != _generation) return;
    _dispatchedRequests += 1;

    final bool? refineFlag = supportsDbsRefinement
        ? isRefinePass
        : null;
    final int? dbsMaxPasses =
        (supportsDbsRefinement && isRefinePass) ? interactiveDbsMaxPasses : null;
    final stopwatch = Stopwatch()..start();

    try {
      frb.PreviewResponse response;
      final cachedDecoded = _usableCachedDecodedRgba;
      final encoded = _encodedBytes;
      final rgba = _sourceRgba ?? cachedDecoded;
      final bool usedEncoded = rgba == null && encoded != null;
      final decodeKeyAtDispatch = _currentDecodeKey;
      final activeHandle = _cachedSourceHandle;

      if (rgba != null) {
        if (activeHandle != null) {
          try {
            response = await _renderRgba(
              frb.PreviewRequest(
                generation: requestGen,
                width: _panelWidth,
                height: _panelHeight,
                rgba: Uint8List(0),
                colorSchemeWire: _colorSchemeWire,
                paletteName: _paletteName,
                algorithm: _params.algorithm,
                contrast: _params.contrast,
                exposure: _params.exposure,
                saturation: _params.saturation,
                autoContrast: _params.autoContrast,
                toneMapKnee: _params.toneMapKnee,
                refineDithering: refineFlag,
                dbsMaxPasses: dbsMaxPasses,
                sourceHandle: activeHandle,
              ),
            );
          } catch (_) {
            // Handle was evicted from Rust's 4-entry LRU: fall back cleanly to full RGBA.
            if (_cachedSourceHandle == activeHandle) {
              _cachedSourceHandle = null;
            }
            response = await _renderRgba(
              frb.PreviewRequest(
                generation: requestGen,
                width: _panelWidth,
                height: _panelHeight,
                rgba: rgba,
                colorSchemeWire: _colorSchemeWire,
                paletteName: _paletteName,
                algorithm: _params.algorithm,
                contrast: _params.contrast,
                exposure: _params.exposure,
                saturation: _params.saturation,
                autoContrast: _params.autoContrast,
                toneMapKnee: _params.toneMapKnee,
                refineDithering: refineFlag,
                dbsMaxPasses: dbsMaxPasses,
              ),
            );
          }
        } else {
          response = await _renderRgba(
            frb.PreviewRequest(
              generation: requestGen,
              width: _panelWidth,
              height: _panelHeight,
              rgba: rgba,
              colorSchemeWire: _colorSchemeWire,
              paletteName: _paletteName,
              algorithm: _params.algorithm,
              contrast: _params.contrast,
              exposure: _params.exposure,
              saturation: _params.saturation,
              autoContrast: _params.autoContrast,
              toneMapKnee: _params.toneMapKnee,
              refineDithering: refineFlag,
              dbsMaxPasses: dbsMaxPasses,
            ),
          );
        }
      } else if (encoded != null) {
        response = await _renderEncoded(
          frb.EncodedPreviewRequest(
            generation: requestGen,
            width: _panelWidth,
            height: _panelHeight,
            bytes: encoded,
            colorSchemeWire: _colorSchemeWire,
            paletteName: _paletteName,
            algorithm: _params.algorithm,
            rotationDeg: _params.rotationDeg,
            fitMode: _params.fitMode,
            contrast: _params.contrast,
            exposure: _params.exposure,
            saturation: _params.saturation,
            autoContrast: _params.autoContrast,
            toneMapKnee: _params.toneMapKnee,
            refineDithering: refineFlag,
            dbsMaxPasses: dbsMaxPasses,
          ),
        );
      } else {
        return;
      }

      stopwatch.stop();
      debugPrint(
        '[loupe] pass=${isRefinePass ? "dbs" : "fast"} '
        'renderMs=${stopwatch.elapsedMilliseconds} '
        'maxPasses=${dbsMaxPasses ?? 0}',
      );

      if (_disposed || response.generation != _generation) {
        _staleResponsesDropped += 1;
        return;
      }

      final normalizedSource = response.sourceRgba;
      if (usedEncoded &&
          normalizedSource != null &&
          decodeKeyAtDispatch == _currentDecodeKey) {
        _cachedDecodedSourceRgba = normalizedSource;
        _cachedDecodedKey = decodeKeyAtDispatch;
      }
      if (response.sourceHandle != null &&
          decodeKeyAtDispatch == _currentDecodeKey) {
        _cachedSourceHandle = response.sourceHandle;
      }

      _latestResponse = response;
      _appliedGeneration = response.generation;
      _previewBusy = false;
      _isRefining = false;
      _isRefined = isRefinePass;
      _previewError = null;

      _ditheredSlot.update(
        pixels: response.previewRgba,
        width: response.width,
        height: response.height,
        generation: response.generation,
        currentSourceGeneration: () => _generation,
      );

      if (normalizedSource != null) {
        _sourceDecodeGen = _sourceDecodeGen + BigInt.one;
        final srcGen = _sourceDecodeGen;
        _sourceSlot.update(
          pixels: normalizedSource,
          width: response.width,
          height: response.height,
          generation: srcGen,
          currentSourceGeneration: () => _sourceDecodeGen,
        );
      }

      _safeNotify();

      if (!isRefinePass && supportsDbsRefinement) {
        _scheduleRefinePass(requestGen);
      }
    } catch (err) {
      if (_disposed || requestGen != _generation) {
        _staleResponsesDropped += 1;
        return;
      }
      _previewBusy = false;
      _isRefining = false;
      _previewError = formatStudioError(err, context: 'loupe.preview');
      _safeNotify();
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
    _debounceTimer?.cancel();
    _debounceTimer = null;
    _refineTimer?.cancel();
    _refineTimer = null;
    _sourceSlot.dispose();
    _ditheredSlot.dispose();
    viewportTransform.dispose();
    _sourceRgba = null;
    _encodedBytes = null;
    _cachedDecodedSourceRgba = null;
    _cachedDecodedKey = null;
    _cachedSourceHandle = null;
    _latestResponse = null;
    super.dispose();
  }
}
