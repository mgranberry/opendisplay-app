import 'dart:async';
import 'dart:math' as math;

import 'package:flutter/foundation.dart';

/// Aspect-ratio preset for the Studio smart-crop toolbar (`OD-56`).
enum SmartCropAspectPreset {
  panel('Panel'),
  ratio4x3('4:3'),
  ratio16x9('16:9'),
  ratio1x1('1:1'),
  free('Free');

  const SmartCropAspectPreset(this.label);

  final String label;

  /// Effective `width / height` ratio for [panelWidth] x [panelHeight], or
  /// `null` when unlocked (`free`).
  double? resolveRatio(int panelWidth, int panelHeight) {
    return switch (this) {
      SmartCropAspectPreset.panel =>
        panelWidth > 0 && panelHeight > 0 ? panelWidth / panelHeight : null,
      SmartCropAspectPreset.ratio4x3 => 4.0 / 3.0,
      SmartCropAspectPreset.ratio16x9 => 16.0 / 9.0,
      SmartCropAspectPreset.ratio1x1 => 1.0,
      SmartCropAspectPreset.free => null,
    };
  }
}

/// Framing policy matching `od_photo::FitMode`.
enum SmartCropFitMode {
  cover('cover', 'Fill'),
  contain('contain', 'Fit to Screen'),
  stretch('stretch', 'Stretch');

  const SmartCropFitMode(this.wireName, this.label);

  final String wireName;
  final String label;
}

/// Normalized `[0.0, 1.0]` crop rectangle in post-rotation source space.
@immutable
class SmartCropRect {
  const SmartCropRect({
    required this.x,
    required this.y,
    required this.width,
    required this.height,
  });

  static const SmartCropRect full = SmartCropRect(
    x: 0.0,
    y: 0.0,
    width: 1.0,
    height: 1.0,
  );

  final double x;
  final double y;
  final double width;
  final double height;

  double get right => x + width;
  double get bottom => y + height;
  double get centerX => x + width * 0.5;
  double get centerY => y + height * 0.5;

  SmartCropRect clamped({double minExtent = 0.08}) {
    final minE = minExtent.clamp(0.01, 1.0);
    final w = width.isFinite ? width.clamp(minE, 1.0) : 1.0;
    final h = height.isFinite ? height.clamp(minE, 1.0) : 1.0;
    final cx = x.isFinite ? x.clamp(0.0, (1.0 - w).clamp(0.0, 1.0)) : 0.0;
    final cy = y.isFinite ? y.clamp(0.0, (1.0 - h).clamp(0.0, 1.0)) : 0.0;
    return SmartCropRect(x: cx, y: cy, width: w, height: h);
  }

  SmartCropRect copyWith({
    double? x,
    double? y,
    double? width,
    double? height,
  }) {
    return SmartCropRect(
      x: x ?? this.x,
      y: y ?? this.y,
      width: width ?? this.width,
      height: height ?? this.height,
    );
  }

  @override
  bool operator ==(Object other) =>
      identical(this, other) ||
      other is SmartCropRect &&
          runtimeType == other.runtimeType &&
          (x - other.x).abs() < 1e-6 &&
          (y - other.y).abs() < 1e-6 &&
          (width - other.width).abs() < 1e-6 &&
          (height - other.height).abs() < 1e-6;

  @override
  int get hashCode => Object.hash(
    (x * 1e5).round(),
    (y * 1e5).round(),
    (width * 1e5).round(),
    (height * 1e5).round(),
  );
}

/// Interactive crop corner handle used by [constrainAspectLockedCornerRect].
enum SmartCropCornerHandle { topLeft, topRight, bottomLeft, bottomRight }

/// Computes an aspect-locked (or free) crop rectangle when dragging a corner
/// [handle] from [start] by normalized deltas `(dx, dy)` in `[0..1]` source
/// space.
///
/// When [targetAspectRatio] is non-null and `srcWidth > 0 && srcHeight > 0`,
/// enforces `normW / normH == targetAspectRatio / (srcWidth / srcHeight)`
/// while pinning the opposite corner and staying inside `[0..1] × [0..1]`.
SmartCropRect constrainAspectLockedCornerRect({
  required SmartCropCornerHandle handle,
  required SmartCropRect start,
  required double dx,
  required double dy,
  required int srcWidth,
  required int srcHeight,
  double? targetAspectRatio,
  double minExtent = 0.12,
}) {
  final double anchorX;
  final double anchorY;
  final double maxW;
  final double maxH;
  final double rawW;
  final double rawH;

  switch (handle) {
    case SmartCropCornerHandle.topLeft:
      anchorX = start.right;
      anchorY = start.bottom;
      maxW = anchorX;
      maxH = anchorY;
      rawW = (anchorX - (start.x + dx)).clamp(0.0, maxW);
      rawH = (anchorY - (start.y + dy)).clamp(0.0, maxH);
    case SmartCropCornerHandle.topRight:
      anchorX = start.x;
      anchorY = start.bottom;
      maxW = 1.0 - anchorX;
      maxH = anchorY;
      rawW = ((start.right + dx) - anchorX).clamp(0.0, maxW);
      rawH = (anchorY - (start.y + dy)).clamp(0.0, maxH);
    case SmartCropCornerHandle.bottomLeft:
      anchorX = start.right;
      anchorY = start.y;
      maxW = anchorX;
      maxH = 1.0 - anchorY;
      rawW = (anchorX - (start.x + dx)).clamp(0.0, maxW);
      rawH = ((start.bottom + dy) - anchorY).clamp(0.0, maxH);
    case SmartCropCornerHandle.bottomRight:
      anchorX = start.x;
      anchorY = start.y;
      maxW = 1.0 - anchorX;
      maxH = 1.0 - anchorY;
      rawW = ((start.right + dx) - anchorX).clamp(0.0, maxW);
      rawH = ((start.bottom + dy) - anchorY).clamp(0.0, maxH);
  }

  final double? normAspect =
      (targetAspectRatio != null &&
          targetAspectRatio > 0 &&
          srcWidth > 0 &&
          srcHeight > 0)
      ? targetAspectRatio / (srcWidth / srcHeight)
      : null;

  double w;
  double h;
  if (normAspect != null) {
    final fitMaxW = math.min(maxW, maxH * normAspect);
    // Apply minExtent to the major normalized edge with a 0.03 minor-edge floor
    // so tall/wide aspect ratios remain smoothly resizable instead of freezing.
    final minWGoal = normAspect >= 1.0
        ? math.max(minExtent, 0.03 * normAspect)
        : math.max(0.03, minExtent * normAspect);
    final effectiveMinW = math.min(minWGoal, fitMaxW);
    if (rawW / math.max(rawH, 1e-6) > normAspect) {
      w = rawH * normAspect;
    } else {
      w = rawW;
    }
    w = w.clamp(effectiveMinW, fitMaxW);
    h = w / normAspect;
  } else {
    final effMinW = math.min(minExtent, maxW);
    final effMinH = math.min(minExtent, maxH);
    w = rawW.clamp(effMinW, maxW);
    h = rawH.clamp(effMinH, maxH);
  }

  final double x;
  final double y;
  switch (handle) {
    case SmartCropCornerHandle.topLeft:
      x = anchorX - w;
      y = anchorY - h;
    case SmartCropCornerHandle.topRight:
      x = anchorX;
      y = anchorY - h;
    case SmartCropCornerHandle.bottomLeft:
      x = anchorX - w;
      y = anchorY;
    case SmartCropCornerHandle.bottomRight:
      x = anchorX;
      y = anchorY;
  }

  return SmartCropRect(
    x: x.clamp(0.0, (1.0 - w).clamp(0.0, 1.0)),
    y: y.clamp(0.0, (1.0 - h).clamp(0.0, 1.0)),
    width: w.clamp(0.0, 1.0),
    height: h.clamp(0.0, 1.0),
  );
}

/// Re-fits [current] around its center to preserve [targetAspectRatio] in
/// pixel space after [srcWidth] × [srcHeight] changes (e.g. 90°/radial
/// rotation of an oriented source).
SmartCropRect refitCropRectToAspect({
  required SmartCropRect current,
  required int srcWidth,
  required int srcHeight,
  required double targetAspectRatio,
}) {
  if (srcWidth <= 0 || srcHeight <= 0 || targetAspectRatio <= 0) {
    return current;
  }
  final normAspect = targetAspectRatio / (srcWidth / srcHeight);
  final maxW = math.min(1.0, normAspect);
  double w;
  double h;
  if (current.width / math.max(current.height, 1e-6) > normAspect) {
    h = current.height.clamp(0.03, 1.0);
    w = h * normAspect;
  } else {
    w = current.width.clamp(0.03, 1.0);
    h = w / normAspect;
  }
  if (w > maxW) {
    w = maxW;
    h = w / normAspect;
  }
  if (h > 1.0) {
    h = 1.0;
    w = h * normAspect;
  }
  final x = (current.centerX - w * 0.5).clamp(0.0, (1.0 - w).clamp(0.0, 1.0));
  final y = (current.centerY - h * 0.5).clamp(0.0, (1.0 - h).clamp(0.0, 1.0));
  return SmartCropRect(x: x, y: y, width: w, height: h);
}

/// Active target panel geometry and Pipe capability.
@immutable
class SmartCropTargetDevice {
  const SmartCropTargetDevice({
    required this.deviceId,
    required this.displayName,
    required this.panelWidth,
    required this.panelHeight,
    required this.colorSchemeWire,
    this.paletteName,
    this.supportsPipe = true,
    this.deviceRotationDeg = 0,
  });

  final String deviceId;
  final String displayName;
  final int panelWidth;
  final int panelHeight;
  final int colorSchemeWire;
  final String? paletteName;
  final bool supportsPipe;
  final int deviceRotationDeg;

  double get aspectRatio =>
      panelWidth > 0 && panelHeight > 0 ? panelWidth / panelHeight : 4.0 / 3.0;

  @override
  bool operator ==(Object other) =>
      identical(this, other) ||
      other is SmartCropTargetDevice &&
          runtimeType == other.runtimeType &&
          deviceId == other.deviceId &&
          displayName == other.displayName &&
          panelWidth == other.panelWidth &&
          panelHeight == other.panelHeight &&
          colorSchemeWire == other.colorSchemeWire &&
          paletteName == other.paletteName &&
          supportsPipe == other.supportsPipe &&
          deviceRotationDeg == other.deviceRotationDeg;

  @override
  int get hashCode => Object.hash(
    deviceId,
    displayName,
    panelWidth,
    panelHeight,
    colorSchemeWire,
    paletteName,
    supportsPipe,
    deviceRotationDeg,
  );
}

/// Immutable framing and rotation settings owned by [SmartCropController].
@immutable
class SmartCropTransformState {
  const SmartCropTransformState({
    this.rotationDeg = 0.0,
    this.flipHorizontal = false,
    this.flipVertical = false,
    this.fitMode = SmartCropFitMode.cover,
    this.aspectPreset = SmartCropAspectPreset.panel,
    this.cropRect = SmartCropRect.full,
    this.saliencyEnabled = true,
    this.isManualCrop = false,
  });

  static const double minRotationDeg = -180.0;
  static const double maxRotationDeg = 180.0;

  final double rotationDeg;
  final bool flipHorizontal;
  final bool flipVertical;
  final SmartCropFitMode fitMode;
  final SmartCropAspectPreset aspectPreset;
  final SmartCropRect cropRect;
  final bool saliencyEnabled;
  final bool isManualCrop;

  SmartCropTransformState copyWith({
    double? rotationDeg,
    bool? flipHorizontal,
    bool? flipVertical,
    SmartCropFitMode? fitMode,
    SmartCropAspectPreset? aspectPreset,
    SmartCropRect? cropRect,
    bool? saliencyEnabled,
    bool? isManualCrop,
  }) {
    return SmartCropTransformState(
      rotationDeg: (rotationDeg ?? this.rotationDeg).clamp(
        minRotationDeg,
        maxRotationDeg,
      ),
      flipHorizontal: flipHorizontal ?? this.flipHorizontal,
      flipVertical: flipVertical ?? this.flipVertical,
      fitMode: fitMode ?? this.fitMode,
      aspectPreset: aspectPreset ?? this.aspectPreset,
      cropRect: cropRect ?? this.cropRect,
      saliencyEnabled: saliencyEnabled ?? this.saliencyEnabled,
      isManualCrop: isManualCrop ?? this.isManualCrop,
    );
  }
}

/// Visual saliency analysis output.
@immutable
class SaliencyResult {
  const SaliencyResult({
    required this.centerX,
    required this.centerY,
    required this.suggestedCrop,
    required this.score,
  });

  final double centerX;
  final double centerY;
  final SmartCropRect suggestedCrop;
  final double score;
}

/// Single source of truth for the exact panel-sized cropped + dithered frame.
/// Both the live preview and the upload queue consume this exact object.
@immutable
class SmartCropRenderedFrame {
  const SmartCropRenderedFrame({
    required this.generation,
    required this.deviceId,
    required this.width,
    required this.height,
    required this.colorSchemeWire,
    required this.croppedRgba,
    required this.previewRgba,
    required this.canonicalPixels,
    required this.fingerprintHex,
  });

  final int generation;
  final String deviceId;
  final int width;
  final int height;
  final int colorSchemeWire;
  final Uint8List croppedRgba;
  final Uint8List previewRgba;
  final Uint8List canonicalPixels;
  final String fingerprintHex;
}

enum SmartCropTransferStage { idle, queued, sending, completed, error }

/// Live progress update surfaced during upward flick-to-send.
@immutable
class SmartCropTransferProgress {
  const SmartCropTransferProgress({
    required this.stage,
    required this.fraction,
    this.message,
    this.downgradedNotice,
  });

  final SmartCropTransferStage stage;
  final double fraction;
  final String? message;
  final String? downgradedNotice;
}

/// Payload handed to the normal upload queue/callback when flick-to-send fires.
@immutable
class SmartCropUploadPayload {
  const SmartCropUploadPayload({
    required this.device,
    required this.frame,
    required this.preferPipe,
    required this.refreshIntent,
    this.downgradeReason,
  });

  final SmartCropTargetDevice device;
  final SmartCropRenderedFrame frame;
  final bool preferPipe;
  final String refreshIntent;
  final String? downgradeReason;
}

/// Final outcome returned by the upload queue callback.
@immutable
class SmartCropUploadOutcome {
  const SmartCropUploadOutcome({
    required this.usedPipe,
    this.downgradedNotice,
    this.summaryMessage,
  });

  final bool usedPipe;
  final String? downgradedNotice;
  final String? summaryMessage;
}

typedef SmartCropProgressSink =
    void Function(SmartCropTransferProgress progress);

typedef SmartCropSendHandler =
    Future<SmartCropUploadOutcome> Function(
      SmartCropUploadPayload payload,
      SmartCropProgressSink onProgress,
    );
