// ignore_for_file: prefer_initializing_formals
import 'dart:async';
import 'dart:math' as math;
import 'dart:ui' as ui;

import 'package:flutter/foundation.dart';

import '../bridge/studio_bridge.dart';
import '../rust/api.dart' as frb;
import '../shell/preview_image_cache.dart';
import '../widgets/dither_loupe_controller.dart' show RgbaPreviewRenderer;
import '../widgets/error_formatter.dart';
import 'smart_crop_bridge.dart';
import 'smart_crop_models.dart';

part 'smart_crop_controller_render.dart';

/// Single authoritative owner for OD-56 exact-size smart crop, radial rotation,
/// live OKLab preview synchronization, and upward flick-to-send dispatch.
///
/// Interactive edits run on a Rust-downscaled editing proxy (`<= 1600 px` long
/// edge) for instant responsiveness, while [flickSend] exports once from the
/// retained full-resolution source when proxy-downscaled so tight crops stay
/// crisp at exact `panelWidth × panelHeight`.
class SmartCropController extends ChangeNotifier {
  SmartCropController({
    required SmartCropTargetDevice initialDevice,
    SmartCropTransformState initialTransform = const SmartCropTransformState(),
    String algorithm = 'floyd_steinberg',
    double exposure = 1.0,
    double contrast = 1.0,
    double saturation = 1.0,
    double toneMapKnee = 0.0,
    bool autoContrast = false,
    StudioBridge? bridge,
    SmartCropBridge? cropBridge,
    RgbaPreviewRenderer? renderRgba,
    RgbaPreviewDecoder? imageDecoder,
    int editingProxyMaxEdge = defaultEditingProxyMaxEdge,
    this.onSend,
  }) : _device = initialDevice,
       _transform = initialTransform,
       _algorithm = algorithm,
       _exposure = exposure,
       _contrast = contrast,
       _saturation = saturation,
       _toneMapKnee = toneMapKnee,
       _autoContrast = autoContrast,
       _editingProxyMaxEdge = editingProxyMaxEdge,
       _cropBridge = cropBridge ?? const RustSmartCropBridge(),
       _renderRgba =
           renderRgba ??
           (bridge != null
               ? bridge.renderPreviewRgba
               : _defaultRustRenderRgba) {
    final decoder = imageDecoder ?? _defaultRgbaDecode;
    _orientedSourceSlot = PreviewImageSlot(
      onUpdated: _safeNotify,
      decoder: decoder,
    );
    _previewSlot = PreviewImageSlot(onUpdated: _safeNotify, decoder: decoder);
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

  /// Maximum long edge (px) for the Rust-downscaled interactive editing proxy.
  static const int defaultEditingProxyMaxEdge = 1600;

  final int _editingProxyMaxEdge;
  final SmartCropBridge _cropBridge;
  final RgbaPreviewRenderer _renderRgba;
  final SmartCropSendHandler? onSend;

  late final PreviewImageSlot _orientedSourceSlot;
  late final PreviewImageSlot _previewSlot;

  bool _disposed = false;
  SmartCropTargetDevice _device;
  SmartCropTransformState _transform;

  // Full-resolution source (retained for crisp final export) + Rust editing proxy.
  int _rawWidth = 0;
  int _rawHeight = 0;
  Uint8List? _rawRgba;
  int _editingWidth = 0;
  int _editingHeight = 0;
  Uint8List? _editingRgba;
  int _exifOrientation = 1;

  // Oriented canvas pixels (after EXIF + device rot + flip H/V + radial rot).
  int _orientedGeneration = 0;
  int _autoCropGeneration = 0;
  int _orientedWidth = 0;
  int _orientedHeight = 0;
  Uint8List? _orientedRgba;
  BigInt? _orientedSourceHandle;
  double _orientedRotationDeg = 0.0;
  double? _draftRotationDeg;
  SaliencyResult? _latestSaliency;

  // Live OKLab dither settings (kept in sync with Studio preview).
  String _algorithm;
  double _exposure;
  double _contrast;
  double _saturation;
  double _toneMapKnee;
  bool _autoContrast;

  // Generation-fenced exact-size cropped + dithered frame.
  int _generation = 0;
  _CropRenderPhase _renderPhase = const _CropRenderIdle();
  Completer<void>? _renderDrainCompleter;
  bool _previewBusy = false;
  String? _previewError;
  SmartCropRenderedFrame? _renderedFrame;
  bool _renderedFrameIsFullRes = false;

  // Flick-to-send queue state.
  SmartCropTransferProgress _transferProgress = const SmartCropTransferProgress(
    stage: SmartCropTransferStage.idle,
    fraction: 0.0,
  );
  SmartCropUploadOutcome? _lastOutcome;
  String? _sendError;
  bool _sending = false;

  bool get isDisposed => _disposed;
  SmartCropTargetDevice get targetDevice => _device;
  SmartCropTransformState get transform => _transform;
  bool get hasSource =>
      _editingRgba != null && _editingWidth > 0 && _editingHeight > 0;
  bool get _isProxyDownscaled =>
      _rawRgba != null &&
      (_rawWidth != _editingWidth || _rawHeight != _editingHeight);
  int get rawWidth => _rawWidth;
  int get rawHeight => _rawHeight;
  int get editingProxyWidth => _editingWidth;
  int get editingProxyHeight => _editingHeight;
  int get orientedWidth => _orientedWidth;
  int get orientedHeight => _orientedHeight;
  Uint8List? get orientedRgba => _orientedRgba;
  SaliencyResult? get latestSaliency => _latestSaliency;

  /// Active rotation angle shown on the radial dial (includes live draft angle
  /// during pointer drag before FFI commit).
  double get displayRotationDeg => _draftRotationDeg ?? _transform.rotationDeg;

  /// Pending angular delta (degrees CW) between the live/target rotation and
  /// the currently decoded [orientedSourceImage], used for 60–120 fps GPU
  /// preview rotation with zero FFI work during dial drags.
  double get pendingRotationDeltaDeg =>
      displayRotationDeg - _orientedRotationDeg;

  ui.Image? get orientedSourceImage => _orientedSourceSlot.image;
  ui.Image? get previewImage => _previewSlot.image;

  String get algorithm => _algorithm;
  double get exposure => _exposure;
  double get contrast => _contrast;
  double get saturation => _saturation;
  double get toneMapKnee => _toneMapKnee;
  bool get autoContrast => _autoContrast;

  int get generation => _generation;
  bool get previewBusy => _previewBusy;
  String? get previewError => _previewError;
  SmartCropRenderedFrame? get renderedFrame => _renderedFrame;

  SmartCropTransferProgress get transferProgress => _transferProgress;
  SmartCropUploadOutcome? get lastOutcome => _lastOutcome;
  String? get sendError => _sendError;
  bool get isSending => _sending;

  void clearSendError() {
    if (_disposed || _sendError == null) return;
    _sendError = null;
    if (_transferProgress.stage == SmartCropTransferStage.error) {
      _transferProgress = const SmartCropTransferProgress(
        stage: SmartCropTransferStage.idle,
        fraction: 0.0,
      );
    }
    _safeNotify();
  }

  /// Effective aspect ratio locked by the current preset and active device, or
  /// `null` when unlocked (`SmartCropAspectPreset.free`).
  double? get effectiveAspectRatio => _transform.aspectPreset.resolveRatio(
    _device.panelWidth,
    _device.panelHeight,
  );

  /// Load a new source RGBA8888 image with optional EXIF orientation (`1..=8`),
  /// retain full-resolution pixels for export, downscale oversize sources once
  /// in Rust to an interactive editing proxy, and render the live preview.
  Future<void> loadSourceRgba({
    required int width,
    required int height,
    required Uint8List rgba,
    int exifOrientation = 1,
  }) async {
    if (_disposed || width <= 0 || height <= 0) return;
    final loadGen = ++_orientedGeneration;
    final rawCopy = Uint8List.fromList(rgba);
    _rawWidth = width;
    _rawHeight = height;
    _rawRgba = rawCopy;
    _exifOrientation = exifOrientation;
    _draftRotationDeg = null;
    _renderedFrameIsFullRes = false;
    _transform = _transform.copyWith(isManualCrop: false);

    final effectiveMaxEdge = math.max(
      _editingProxyMaxEdge,
      math.max(_device.panelWidth, _device.panelHeight),
    );
    final longEdge = math.max(width, height);
    if (longEdge > effectiveMaxEdge) {
      final scale = effectiveMaxEdge / longEdge;
      final proxyW = math.max(1, (width * scale).round());
      final proxyH = math.max(1, (height * scale).round());
      final proxyRgba = await _cropBridge.cropAndResizeToExactPanel(
        srcWidth: width,
        srcHeight: height,
        srcRgba: rawCopy,
        targetWidth: proxyW,
        targetHeight: proxyH,
        cropRect: SmartCropRect.full,
        fitMode: SmartCropFitMode.stretch,
        aspectPreset: SmartCropAspectPreset.free,
      );
      if (_disposed || loadGen != _orientedGeneration) return;
      _editingWidth = proxyW;
      _editingHeight = proxyH;
      _editingRgba = proxyRgba;
    } else {
      _editingWidth = width;
      _editingHeight = height;
      _editingRgba = rawCopy;
    }

    final current = await _rebuildOrientedSource(recomputeCrop: true);
    if (!current) return;
    await _renderExactPanelPreview();
  }

  /// Switch the active target display and re-sync crop & preview.
  Future<void> setTargetDevice(SmartCropTargetDevice device) async {
    if (_disposed || _device == device) return;
    final rotationChanged =
        _device.deviceRotationDeg != device.deviceRotationDeg;
    _device = device;
    if (hasSource) {
      if (rotationChanged) {
        final current = await _rebuildOrientedSource(recomputeCrop: true);
        if (!current) return;
      } else if (!_transform.isManualCrop ||
          _transform.aspectPreset == SmartCropAspectPreset.panel) {
        final current = await _recomputeAutoCropRect();
        if (!current) return;
      }
      await _renderExactPanelPreview();
    } else {
      _safeNotify();
    }
  }

  /// Update the live GPU rotation preview angle while dragging the radial dial
  /// with zero FFI traffic. Call [commitDraftRotationDeg] on pointer release.
  void setDraftRotationDeg(double degrees) {
    if (_disposed) return;
    final clamped = degrees.clamp(
      SmartCropTransformState.minRotationDeg,
      SmartCropTransformState.maxRotationDeg,
    );
    if ((displayRotationDeg - clamped).abs() < 1e-4) return;
    _draftRotationDeg = clamped;
    _safeNotify();
  }

  /// Discard an uncommitted live dial rotation drag (e.g. on pointer cancel).
  void cancelDraftRotationDeg() {
    if (_disposed || _draftRotationDeg == null) return;
    _draftRotationDeg = null;
    _safeNotify();
  }

  /// Commit the live radial dial rotation angle through Rust orientation +
  /// exact panel preview rendering.
  Future<void> commitDraftRotationDeg([double? degrees]) {
    final target = degrees ?? _draftRotationDeg;
    _draftRotationDeg = null;
    if (target == null) return Future<void>.value();
    return setRotationDeg(target);
  }

  /// Set radial rotation angle in degrees (`-180.0..=180.0`, clockwise).
  Future<void> setRotationDeg(double degrees) async {
    if (_disposed) return;
    final clamped = degrees.clamp(
      SmartCropTransformState.minRotationDeg,
      SmartCropTransformState.maxRotationDeg,
    );
    _draftRotationDeg = null;
    if ((_transform.rotationDeg - clamped).abs() < 1e-4) {
      _safeNotify();
      return;
    }
    _transform = _transform.copyWith(rotationDeg: clamped);
    _safeNotify();
    if (hasSource) {
      final current = await _rebuildOrientedSource(
        recomputeCrop: !_transform.isManualCrop,
      );
      if (!current) return;
      await _renderExactPanelPreview();
    }
  }

  /// Step rotation by 90 degrees clockwise or counter-clockwise.
  Future<void> rotateBy90({bool clockwise = true}) {
    final delta = clockwise ? 90.0 : -90.0;
    var next = _transform.rotationDeg + delta;
    while (next > 180.0) {
      next -= 360.0;
    }
    while (next < -180.0) {
      next += 360.0;
    }
    return setRotationDeg(next);
  }

  Future<void> rotate180() {
    var next = _transform.rotationDeg + 180.0;
    while (next > 180.0) {
      next -= 360.0;
    }
    return setRotationDeg(next);
  }

  Future<void> straighten() => setRotationDeg(0.0);

  Future<void> toggleFlipHorizontal() async {
    if (_disposed) return;
    _transform = _transform.copyWith(
      flipHorizontal: !_transform.flipHorizontal,
    );
    if (hasSource) {
      final current = await _rebuildOrientedSource(
        recomputeCrop: !_transform.isManualCrop,
      );
      if (!current) return;
      await _renderExactPanelPreview();
    } else {
      _safeNotify();
    }
  }

  Future<void> toggleFlipVertical() async {
    if (_disposed) return;
    _transform = _transform.copyWith(flipVertical: !_transform.flipVertical);
    if (hasSource) {
      final current = await _rebuildOrientedSource(
        recomputeCrop: !_transform.isManualCrop,
      );
      if (!current) return;
      await _renderExactPanelPreview();
    } else {
      _safeNotify();
    }
  }

  Future<void> setFitMode(SmartCropFitMode fitMode) async {
    if (_disposed || _transform.fitMode == fitMode) return;
    _autoCropGeneration++;
    _transform = _transform.copyWith(
      fitMode: fitMode,
      isManualCrop: false,
      cropRect: fitMode == SmartCropFitMode.contain
          ? SmartCropRect.full
          : _transform.cropRect,
    );
    if (hasSource) {
      if (fitMode == SmartCropFitMode.cover) {
        final current = await _recomputeAutoCropRect();
        if (!current) return;
      } else {
        _transform = _transform.copyWith(cropRect: SmartCropRect.full);
      }
      await _renderExactPanelPreview();
    } else {
      _safeNotify();
    }
  }

  Future<void> setAspectPreset(SmartCropAspectPreset preset) async {
    if (_disposed) return;
    _autoCropGeneration++;
    _transform = _transform.copyWith(
      aspectPreset: preset,
      fitMode: SmartCropFitMode.cover,
      isManualCrop: false,
    );
    if (hasSource) {
      final current = await _recomputeAutoCropRect();
      if (!current) return;
      await _renderExactPanelPreview();
    } else {
      _safeNotify();
    }
  }

  Future<void> setManualCropRect(SmartCropRect rect) async {
    if (_disposed) return;
    _autoCropGeneration++;
    final clamped = rect.clamped(minExtent: 0.02);
    _transform = _transform.copyWith(
      cropRect: clamped,
      fitMode: SmartCropFitMode.cover,
      isManualCrop: true,
    );
    _safeNotify();
    if (hasSource) {
      await _renderExactPanelPreview();
    }
  }

  Future<void> applySmartSaliencyCrop() async {
    if (_disposed) return;
    _autoCropGeneration++;
    _transform = _transform.copyWith(
      saliencyEnabled: true,
      isManualCrop: false,
      fitMode: SmartCropFitMode.cover,
    );
    if (hasSource) {
      final current = await _recomputeAutoCropRect();
      if (!current) return;
      await _renderExactPanelPreview();
    } else {
      _safeNotify();
    }
  }

  Future<void> setDitherParams({
    String? algorithm,
    double? exposure,
    double? contrast,
    double? saturation,
    double? toneMapKnee,
    bool? autoContrast,
  }) async {
    if (_disposed) return;
    _algorithm = algorithm ?? _algorithm;
    _exposure = exposure ?? _exposure;
    _contrast = contrast ?? _contrast;
    _saturation = saturation ?? _saturation;
    _toneMapKnee = toneMapKnee ?? _toneMapKnee;
    _autoContrast = autoContrast ?? _autoContrast;
    if (hasSource) {
      await _renderExactPanelPreview();
    } else {
      _safeNotify();
    }
  }

  /// Route an upward flick-to-send gesture through [onSend], exporting once
  /// from the retained full-resolution source when proxy-downscaled so tight
  /// crops upload crisp native pixels.
  Future<SmartCropUploadOutcome?> flickSend({
    String refreshIntent = 'full',
  }) => _executeFlickSend(refreshIntent: refreshIntent);

  void _safeNotify() {
    if (!_disposed) {
      notifyListeners();
    }
  }

  @override
  void dispose() {
    _disposed = true;
    final pendingDrain = _renderDrainCompleter;
    _renderDrainCompleter = null;
    if (pendingDrain != null && !pendingDrain.isCompleted) {
      pendingDrain.complete();
    }
    _orientedSourceSlot.dispose();
    _previewSlot.dispose();
    _rawRgba = null;
    _editingRgba = null;
    _orientedRgba = null;
    _orientedSourceHandle = null;
    _renderedFrame = null;
    super.dispose();
  }
}
