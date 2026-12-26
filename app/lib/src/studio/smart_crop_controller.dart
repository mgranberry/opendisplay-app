// ignore_for_file: prefer_initializing_formals
import 'dart:async';
import 'dart:math' as math;
import 'dart:ui' as ui;

import 'package:flutter/foundation.dart';

import '../bridge/studio_bridge.dart';
import '../rust/api.dart' as frb;
import '../shell/preview_image_cache.dart';
import '../widgets/dither_loupe_controller.dart' show RgbaPreviewRenderer;
import 'smart_crop_bridge.dart';
import 'smart_crop_models.dart';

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

/// Single authoritative owner for OD-56 exact-size smart crop, radial rotation,
/// live OKLab preview synchronization, and upward flick-to-send dispatch.
///
/// Guarantees that the exact same `panelWidth × panelHeight` cropped & dithered
/// frame ([renderedFrame]) is displayed in the live preview and forwarded to
/// the normal upload queue ([onSend]).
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
  /// Prevents 12 MP (~48 MB) photos from copying 48 MB across FFI on every
  /// crop or rotation commit while retaining >= 2× resolution for 800×480 panels.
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

  // Original dimensions + Rust-downscaled interactive editing proxy + EXIF.
  int _rawWidth = 0;
  int _rawHeight = 0;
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

  /// Effective aspect ratio locked by the current preset and active device, or
  /// `null` when unlocked (`SmartCropAspectPreset.free`).
  double? get effectiveAspectRatio =>
      _transform.aspectPreset.resolveRatio(
        _device.panelWidth,
        _device.panelHeight,
      );

  /// Load a new source RGBA8888 image with optional EXIF orientation (`1..=8`),
  /// downscale oversize sources once in Rust to an interactive editing proxy,
  /// compute smart saliency framing for the active panel, and render the live
  /// exact-size preview.
  Future<void> loadSourceRgba({
    required int width,
    required int height,
    required Uint8List rgba,
    int exifOrientation = 1,
  }) async {
    if (_disposed || width <= 0 || height <= 0) return;
    final loadGen = ++_orientedGeneration;
    _rawWidth = width;
    _rawHeight = height;
    _exifOrientation = exifOrientation;
    _draftRotationDeg = null;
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
        srcRgba: rgba,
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
      _editingRgba = Uint8List.fromList(rgba);
    }

    final current = await _rebuildOrientedSource(recomputeCrop: true);
    if (!current) return;
    await _renderExactPanelPreview();
  }

  /// Switch the active target display. Immediately updates exact panel pixel
  /// dimensions, re-syncs the crop rectangle to the new panel's aspect ratio
  /// (when locked to `Panel` or using automatic saliency framing), and
  /// re-renders so crop, preview, and send stay locked in sync.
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

  /// Discard an uncommitted live dial rotation drag (e.g., on pointer cancel).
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

  /// Step rotation by 90 degrees clockwise or counter-clockwise, wrapping cleanly
  /// into `-180..+180`.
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

  /// Rotate 180 degrees.
  Future<void> rotate180() {
    var next = _transform.rotationDeg + 180.0;
    while (next > 180.0) {
      next -= 360.0;
    }
    return setRotationDeg(next);
  }

  /// Straighten (reset radial angle back to `0°`).
  Future<void> straighten() => setRotationDeg(0.0);

  /// Toggle horizontal mirror.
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

  /// Toggle vertical mirror.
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

  /// Change framing fit policy (`cover`, `contain` / Fit to Screen, `stretch`).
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

  /// Select an aspect-ratio preset (`Panel`, `4:3`, `16:9`, `1:1`, `Free`).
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

  /// Apply a user-dragged normalized crop rectangle from the interactive
  /// corner handles or pan gesture.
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

  /// Re-run automatic visual saliency framing for the current panel & aspect.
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

  /// Update live OKLab / dithering parameters and re-render the exact cropped
  /// pixels so preview and send remain identical.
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

  /// Route an upward flick-to-send gesture through the normal upload queue
  /// (`onSend`), sending the exact same cropped & dithered [renderedFrame]
  /// currently previewed. Surfaces Pipe downgrade notices, progress, and errors.
  Future<SmartCropUploadOutcome?> flickSend({
    String refreshIntent = 'full',
  }) async {
    if (_disposed) return null;
    if (_sending) return null;
    if (!hasSource) {
      _sendError = 'No photo selected to send.';
      _transferProgress = SmartCropTransferProgress(
        stage: SmartCropTransferStage.error,
        fraction: 0.0,
        message: _sendError,
      );
      _safeNotify();
      return null;
    }

    // Ensure any pending draft rotation is committed and the rendered frame is
    // up-to-date and matches the active device.
    if (_draftRotationDeg != null) {
      await commitDraftRotationDeg();
    }
    if (_renderPhase is! _CropRenderIdle ||
        _renderedFrame == null ||
        _renderedFrame!.deviceId != _device.deviceId ||
        _renderedFrame!.width != _device.panelWidth ||
        _renderedFrame!.height != _device.panelHeight) {
      await _renderExactPanelPreview();
    }
    final frame = _renderedFrame;
    if (frame == null) {
      _sendError = _previewError ?? 'Preview frame not ready.';
      _transferProgress = SmartCropTransferProgress(
        stage: SmartCropTransferStage.error,
        fraction: 0.0,
        message: _sendError,
      );
      _safeNotify();
      return null;
    }

    final handler = onSend;
    if (handler == null) {
      _sendError = 'Upload queue is not connected.';
      _transferProgress = SmartCropTransferProgress(
        stage: SmartCropTransferStage.error,
        fraction: 0.0,
        message: _sendError,
      );
      _safeNotify();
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
      _sendError = err.toString();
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

  Future<bool> _rebuildOrientedSource({required bool recomputeCrop}) async {
    final source = _editingRgba;
    if (source == null || _editingWidth <= 0 || _editingHeight <= 0) {
      return false;
    }

    final orientedGen = ++_orientedGeneration;
    final appliedRotationDeg = _transform.rotationDeg;
    final oriented = await _cropBridge.prepareOrientedSource(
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
    _orientedRotationDeg = appliedRotationDeg;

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
      final saliency = await _cropBridge.analyzeSaliency(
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

        try {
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
          _previewError = err.toString();
          _safeNotify();
        }

        if (_renderPhase is _CropRenderInFlightWithPending && !_disposed) {
          activeGen = ++_generation;
          continue;
        }
        break;
      }
    } finally {
      _previewBusy = false;
      _renderPhase = const _CropRenderIdle();
      if (identical(_renderDrainCompleter, drainCompleter)) {
        _renderDrainCompleter = null;
      }
      if (!drainCompleter.isCompleted) {
        drainCompleter.complete();
      }
    }
  }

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
    _editingRgba = null;
    _orientedRgba = null;
    _renderedFrame = null;
    super.dispose();
  }
}
