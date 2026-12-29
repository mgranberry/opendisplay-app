import 'dart:typed_data';

import '../bridge/studio_bridge.dart';
import '../rust/api.dart' as frb;
import 'smart_crop_models.dart';

/// Thin Dart facade over the Rust `od-photo::crop` FRB surface (`OD-56`).
///
/// All EXIF orientation, radial rotation, flip, visual saliency analysis,
/// aspect-ratio cover math, and exact panel resampling live in Rust
/// (`crates/od-photo/src/crop.rs` via `crates/od-bridge/src/api.rs`).
abstract class SmartCropBridge {
  SmartCropRect coverCropRect({
    required int srcWidth,
    required int srcHeight,
    required double targetRatio,
  });

  Future<({int width, int height, Uint8List rgba})> prepareOrientedSource({
    required int srcWidth,
    required int srcHeight,
    required Uint8List srcRgba,
    int exifOrientation = 1,
    int deviceRotationDeg = 0,
    bool flipHorizontal = false,
    bool flipVertical = false,
    double userRotationDeg = 0.0,
    int backgroundR = 255,
    int backgroundG = 255,
    int backgroundB = 255,
  });

  Future<({int width, int height, Uint8List rgba, BigInt? sourceHandle})>
  prepareOrientedSourceWithHandle({
    required int srcWidth,
    required int srcHeight,
    required Uint8List srcRgba,
    int exifOrientation = 1,
    int deviceRotationDeg = 0,
    bool flipHorizontal = false,
    bool flipVertical = false,
    double userRotationDeg = 0.0,
    int backgroundR = 255,
    int backgroundG = 255,
    int backgroundB = 255,
  }) async {
    final res = await prepareOrientedSource(
      srcWidth: srcWidth,
      srcHeight: srcHeight,
      srcRgba: srcRgba,
      exifOrientation: exifOrientation,
      deviceRotationDeg: deviceRotationDeg,
      flipHorizontal: flipHorizontal,
      flipVertical: flipVertical,
      userRotationDeg: userRotationDeg,
      backgroundR: backgroundR,
      backgroundG: backgroundG,
      backgroundB: backgroundB,
    );
    return (
      width: res.width,
      height: res.height,
      rgba: res.rgba,
      sourceHandle: null,
    );
  }

  Future<SaliencyResult> analyzeSaliency({
    required int width,
    required int height,
    required Uint8List rgba,
    required double targetAspectRatio,
  });

  Future<SaliencyResult> analyzeSaliencyByHandle({
    required BigInt sourceHandle,
    required int width,
    required int height,
    required Uint8List fallbackRgba,
    required double targetAspectRatio,
  }) {
    return analyzeSaliency(
      width: width,
      height: height,
      rgba: fallbackRgba,
      targetAspectRatio: targetAspectRatio,
    );
  }

  Future<Uint8List> cropAndResizeToExactPanel({
    required int srcWidth,
    required int srcHeight,
    required Uint8List srcRgba,
    required int targetWidth,
    required int targetHeight,
    required SmartCropRect cropRect,
    required SmartCropFitMode fitMode,
    SmartCropAspectPreset aspectPreset = SmartCropAspectPreset.panel,
    bool saliencyFraming = false,
    int backgroundR = 255,
    int backgroundG = 255,
    int backgroundB = 255,
  });
}

/// Production Rust FRB implementation of [SmartCropBridge].
class RustSmartCropBridge implements SmartCropBridge {
  const RustSmartCropBridge();

  @override
  SmartCropRect coverCropRect({
    required int srcWidth,
    required int srcHeight,
    required double targetRatio,
  }) {
    final dto = frb.smartCropCoverFraction(
      srcWidth: srcWidth,
      srcHeight: srcHeight,
      targetRatio: targetRatio,
    );
    return SmartCropRect(
      x: dto.x,
      y: dto.y,
      width: dto.width,
      height: dto.height,
    );
  }

  @override
  Future<({int width, int height, Uint8List rgba})> prepareOrientedSource({
    required int srcWidth,
    required int srcHeight,
    required Uint8List srcRgba,
    int exifOrientation = 1,
    int deviceRotationDeg = 0,
    bool flipHorizontal = false,
    bool flipVertical = false,
    double userRotationDeg = 0.0,
    int backgroundR = 255,
    int backgroundG = 255,
    int backgroundB = 255,
  }) async {
    await ensureRustLibInitialized();
    final res = await frb.smartCropPrepareOrientedRgba(
      req: frb.SmartCropOrientRequest(
        srcWidth: srcWidth,
        srcHeight: srcHeight,
        srcRgba: srcRgba,
        exifOrientation: exifOrientation,
        deviceRotationDeg: deviceRotationDeg,
        flipHorizontal: flipHorizontal,
        flipVertical: flipVertical,
        userRotationDeg: userRotationDeg,
        backgroundR: backgroundR,
        backgroundG: backgroundG,
        backgroundB: backgroundB,
      ),
    );
    return (width: res.width, height: res.height, rgba: res.rgba);
  }

  @override
  Future<({int width, int height, Uint8List rgba, BigInt? sourceHandle})>
  prepareOrientedSourceWithHandle({
    required int srcWidth,
    required int srcHeight,
    required Uint8List srcRgba,
    int exifOrientation = 1,
    int deviceRotationDeg = 0,
    bool flipHorizontal = false,
    bool flipVertical = false,
    double userRotationDeg = 0.0,
    int backgroundR = 255,
    int backgroundG = 255,
    int backgroundB = 255,
  }) async {
    await ensureRustLibInitialized();
    final res = await frb.smartCropPrepareOrientedAndRegister(
      req: frb.SmartCropOrientRequest(
        srcWidth: srcWidth,
        srcHeight: srcHeight,
        srcRgba: srcRgba,
        exifOrientation: exifOrientation,
        deviceRotationDeg: deviceRotationDeg,
        flipHorizontal: flipHorizontal,
        flipVertical: flipVertical,
        userRotationDeg: userRotationDeg,
        backgroundR: backgroundR,
        backgroundG: backgroundG,
        backgroundB: backgroundB,
      ),
    );
    return (
      width: res.width,
      height: res.height,
      rgba: res.rgba,
      sourceHandle: res.sourceHandle,
    );
  }

  @override
  Future<SaliencyResult> analyzeSaliency({
    required int width,
    required int height,
    required Uint8List rgba,
    required double targetAspectRatio,
  }) async {
    await ensureRustLibInitialized();
    final res = await frb.smartCropAnalyzeSaliencyRgba(
      req: frb.SmartCropSaliencyRequest(
        width: width,
        height: height,
        rgba: rgba,
        targetAspectRatio: targetAspectRatio,
      ),
    );
    return SaliencyResult(
      centerX: res.centerX,
      centerY: res.centerY,
      suggestedCrop: SmartCropRect(
        x: res.suggestedCrop.x,
        y: res.suggestedCrop.y,
        width: res.suggestedCrop.width,
        height: res.suggestedCrop.height,
      ),
      score: res.score,
    );
  }

  @override
  Future<SaliencyResult> analyzeSaliencyByHandle({
    required BigInt sourceHandle,
    required int width,
    required int height,
    required Uint8List fallbackRgba,
    required double targetAspectRatio,
  }) async {
    await ensureRustLibInitialized();
    try {
      final res = await frb.smartCropAnalyzeSaliencyHandle(
        sourceHandle: sourceHandle,
        targetAspectRatio: targetAspectRatio,
      );
      return SaliencyResult(
        centerX: res.centerX,
        centerY: res.centerY,
        suggestedCrop: SmartCropRect(
          x: res.suggestedCrop.x,
          y: res.suggestedCrop.y,
          width: res.suggestedCrop.width,
          height: res.suggestedCrop.height,
        ),
        score: res.score,
      );
    } catch (_) {
      return analyzeSaliency(
        width: width,
        height: height,
        rgba: fallbackRgba,
        targetAspectRatio: targetAspectRatio,
      );
    }
  }

  @override
  Future<Uint8List> cropAndResizeToExactPanel({
    required int srcWidth,
    required int srcHeight,
    required Uint8List srcRgba,
    required int targetWidth,
    required int targetHeight,
    required SmartCropRect cropRect,
    required SmartCropFitMode fitMode,
    SmartCropAspectPreset aspectPreset = SmartCropAspectPreset.panel,
    bool saliencyFraming = false,
    int backgroundR = 255,
    int backgroundG = 255,
    int backgroundB = 255,
  }) async {
    await ensureRustLibInitialized();
    final res = await frb.smartCropRgba(
      req: frb.SmartCropRgbaRequest(
        srcWidth: srcWidth,
        srcHeight: srcHeight,
        srcRgba: srcRgba,
        targetWidth: targetWidth,
        targetHeight: targetHeight,
        deviceRotationDeg: 0,
        userRotationDeg: 0.0,
        flipHorizontal: false,
        flipVertical: false,
        fitMode: fitMode.wireName,
        aspectPreset: aspectPreset.label.toLowerCase(),
        manualCrop: fitMode == SmartCropFitMode.cover
            ? frb.SmartCropRectDto(
                x: cropRect.x,
                y: cropRect.y,
                width: cropRect.width,
                height: cropRect.height,
              )
            : null,
        saliencyFraming: saliencyFraming,
        backgroundR: backgroundR,
        backgroundG: backgroundG,
        backgroundB: backgroundB,
      ),
    );
    return res.rgba;
  }
}
