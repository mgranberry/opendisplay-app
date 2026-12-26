part of 'mirror_rules.dart';

/// Persisted global mirroring policy shared between foreground UI and headless
/// background runs (`OD-131` / `OD-132`).
@immutable
class MirrorPolicy {
  const MirrorPolicy({
    this.notificationsEnabled = true,
    this.widgetsEnabled = true,
    this.privacyFilter = MirrorPrivacyFilter.full,
    this.generation = 0,
  });

  final bool notificationsEnabled;
  final bool widgetsEnabled;
  final MirrorPrivacyFilter privacyFilter;

  /// Immutable committed policy generation captured when this snapshot was read
  /// (`OD-145` #1a). Preserved across refreshes so a stale snapshot cannot
  /// accidentally borrow a newer store generation when saved.
  final int generation;

  MirrorPolicy copyWith({
    bool? notificationsEnabled,
    bool? widgetsEnabled,
    MirrorPrivacyFilter? privacyFilter,
    int? generation,
  }) => MirrorPolicy(
    notificationsEnabled: notificationsEnabled ?? this.notificationsEnabled,
    widgetsEnabled: widgetsEnabled ?? this.widgetsEnabled,
    privacyFilter: privacyFilter ?? this.privacyFilter,
    generation: generation ?? this.generation,
  );

  Map<String, Object?> toJson() => {
    'notificationsEnabled': notificationsEnabled,
    'widgetsEnabled': widgetsEnabled,
    'privacyFilter': privacyFilter.name,
  };

  factory MirrorPolicy.fromJson(Map<String, Object?> json) {
    final privStr = json['privacyFilter'] as String? ?? 'full';
    return MirrorPolicy(
      notificationsEnabled: (json['notificationsEnabled'] as bool?) ?? true,
      widgetsEnabled: (json['widgetsEnabled'] as bool?) ?? true,
      privacyFilter: MirrorPrivacyFilter.values.firstWhere(
        (p) => p.name == privStr,
        orElse: () => MirrorPrivacyFilter.icon,
      ),
      generation: (json['policyGeneration'] as num?)?.toInt() ?? 0,
    );
  }

  @override
  bool operator ==(Object other) =>
      other is MirrorPolicy &&
      notificationsEnabled == other.notificationsEnabled &&
      widgetsEnabled == other.widgetsEnabled &&
      privacyFilter == other.privacyFilter;

  @override
  int get hashCode =>
      Object.hash(notificationsEnabled, widgetsEnabled, privacyFilter);
}

enum MirrorRuleKind { notification, widget, layout }

/// Fast, deterministic FNV-1a 32-bit digest hex string for raw bytes.
String mirrorContentHash(Uint8List bytes) {
  var hash = 0x811c9dc5;
  for (var i = 0; i < bytes.length; i++) {
    hash ^= bytes[i];
    hash = (hash * 0x01000193) & 0xFFFFFFFF;
  }
  return '${bytes.length}:${hash.toRadixString(16).padLeft(8, '0')}';
}

/// Normalized `[0.0, 1.0]` crop rectangle within a rendered frame used to
/// gate mirror updates on a specific area (e.g., Dexcom G7's top reading &
/// trend-arrow band while ignoring the 30 s 1-px bottom chart scroll).
@immutable
class WatchRegion {
  const WatchRegion({
    required this.left,
    required this.top,
    required this.right,
    required this.bottom,
  });

  final double left;
  final double top;
  final double right;
  final double bottom;

  /// Top half / header band (`0%..48%` height), matching Dexcom G7's reading
  /// and trend arrow band (`y = 0..282` of `600`).
  static const WatchRegion topHalf = WatchRegion(
    left: 0.0,
    top: 0.0,
    right: 1.0,
    bottom: 0.48,
  );

  /// Top third (`0%..34%` height).
  static const WatchRegion topThird = WatchRegion(
    left: 0.0,
    top: 0.0,
    right: 1.0,
    bottom: 0.34,
  );

  double get width => (right - left).clamp(0.05, 1.0);
  double get height => (bottom - top).clamp(0.05, 1.0);

  WatchRegion normalized() {
    final l = left.clamp(0.0, 0.95);
    final t = top.clamp(0.0, 0.95);
    final r = right.clamp(l + 0.05, 1.0);
    final b = bottom.clamp(t + 0.05, 1.0);
    return WatchRegion(left: l, top: t, right: r, bottom: b);
  }

  String get tag =>
      '${(left * 1000).round()},${(top * 1000).round()},${(right * 1000).round()},${(bottom * 1000).round()}';

  Map<String, Object?> toJson() => {
    'left': left,
    'top': top,
    'right': right,
    'bottom': bottom,
  };

  static WatchRegion? fromJson(Object? raw) {
    if (raw is! Map<Object?, Object?>) return null;
    final l = (raw['left'] as num?)?.toDouble();
    final t = (raw['top'] as num?)?.toDouble();
    final r = (raw['right'] as num?)?.toDouble();
    final b = (raw['bottom'] as num?)?.toDouble();
    if (l == null || t == null || r == null || b == null) return null;
    return WatchRegion(left: l, top: t, right: r, bottom: b).normalized();
  }

  @override
  bool operator ==(Object other) =>
      other is WatchRegion &&
      (left - other.left).abs() < 1e-4 &&
      (top - other.top).abs() < 1e-4 &&
      (right - other.right).abs() < 1e-4 &&
      (bottom - other.bottom).abs() < 1e-4;

  @override
  int get hashCode => Object.hash(
    (left * 1000).round(),
    (top * 1000).round(),
    (right * 1000).round(),
    (bottom * 1000).round(),
  );
}

/// Result of decoding and validating an automatically rendered mirror PNG
/// before signature comparison or upload (`OD-131` / `OD-132`).
@immutable
class MirrorFrameInspection {
  const MirrorFrameInspection({
    required this.signature,
    required this.width,
    required this.height,
    required this.alphaZeroCount,
    required this.nonWhiteCount,
    required this.isValid,
    this.invalidReason,
  });

  final String signature;
  final int width;
  final int height;
  final int alphaZeroCount;
  final int nonWhiteCount;
  final bool isValid;
  final String? invalidReason;
}

/// Decodes [pngBytes] once to raw RGBA, validates dimensions and alpha
/// integrity (catching blank/transparent raster readback failures such as
/// `91cd05a5`), and computes the exact visual signature over [watchRegion].
Future<MirrorFrameInspection> inspectRenderedMirrorFrame(
  Uint8List pngBytes, {
  String tag = '',
  WatchRegion? watchRegion,
  int? expectedWidth,
  int? expectedHeight,
  bool requireOpaqueBackground = true,
}) async {
  if (pngBytes.isEmpty) {
    return MirrorFrameInspection(
      signature: '${mirrorContentHash(pngBytes)}:$tag',
      width: 0,
      height: 0,
      alphaZeroCount: 0,
      nonWhiteCount: 0,
      isValid: false,
      invalidReason: 'empty_png',
    );
  }
  ui.Codec? codec;
  ui.Image? image;
  try {
    codec = await ui.instantiateImageCodec(pngBytes);
    final frame = await codec.getNextFrame();
    image = frame.image;
    final w = image.width;
    final h = image.height;
    final data = await image.toByteData(format: ui.ImageByteFormat.rawRgba);
    if (data == null || w <= 0 || h <= 0) {
      return MirrorFrameInspection(
        signature: '${mirrorContentHash(pngBytes)}:$tag',
        width: w,
        height: h,
        alphaZeroCount: 0,
        nonWhiteCount: 0,
        isValid: false,
        invalidReason: 'rgba_readback_null',
      );
    }
    final rgba = data.buffer.asUint8List();
    final pixelCount = w * h;
    if (rgba.length < pixelCount * 4) {
      return MirrorFrameInspection(
        signature: '${mirrorContentHash(pngBytes)}:$tag',
        width: w,
        height: h,
        alphaZeroCount: pixelCount,
        nonWhiteCount: 0,
        isValid: false,
        invalidReason: 'rgba_truncated',
      );
    }

    var alphaZeroCount = 0;
    var nonWhiteCount = 0;
    for (var i = 0; i < pixelCount * 4; i += 4) {
      final a = rgba[i + 3];
      if (a == 0) {
        alphaZeroCount++;
      } else if (rgba[i] < 250 || rgba[i + 1] < 250 || rgba[i + 2] < 250) {
        nonWhiteCount++;
      }
    }

    String signature;
    if (watchRegion == null) {
      signature = 'rgba:${w}x$h:${mirrorContentHash(rgba)}:$tag';
    } else {
      final r = watchRegion.normalized();
      final x0 = (r.left * w).round().clamp(0, w - 1);
      final y0 = (r.top * h).round().clamp(0, h - 1);
      final x1 = (r.right * w).round().clamp(x0 + 1, w);
      final y1 = (r.bottom * h).round().clamp(y0 + 1, h);
      var hash = 0x811c9dc5;
      var count = 0;
      for (var y = y0; y < y1; y++) {
        final rowStart = (y * w + x0) * 4;
        final rowEnd = (y * w + x1) * 4;
        for (var i = rowStart; i < rowEnd; i++) {
          hash ^= rgba[i];
          hash = (hash * 0x01000193) & 0xFFFFFFFF;
          count++;
        }
      }
      final digest = '$count:${hash.toRadixString(16).padLeft(8, '0')}';
      signature = 'rgba:${w}x$h:wr(${r.tag}):$digest:$tag';
    }

    String? reason;
    if (expectedWidth != null &&
        expectedHeight != null &&
        (w != expectedWidth || h != expectedHeight)) {
      reason = 'dimension_mismatch(${w}x$h!=${expectedWidth}x$expectedHeight)';
    } else if (requireOpaqueBackground && alphaZeroCount > 0) {
      reason = 'transparent_pixels($alphaZeroCount/$pixelCount)';
    } else if (!requireOpaqueBackground && alphaZeroCount >= pixelCount) {
      reason = 'fully_transparent($pixelCount)';
    }

    return MirrorFrameInspection(
      signature: signature,
      width: w,
      height: h,
      alphaZeroCount: alphaZeroCount,
      nonWhiteCount: nonWhiteCount,
      isValid: reason == null,
      invalidReason: reason,
    );
  } catch (_) {
    return MirrorFrameInspection(
      signature: '${mirrorContentHash(pngBytes)}:$tag',
      width: 0,
      height: 0,
      alphaZeroCount: 0,
      nonWhiteCount: 0,
      isValid: false,
      invalidReason: 'decode_failed',
    );
  } finally {
    image?.dispose();
    codec?.dispose();
  }
}

/// Computes an exact FNV-1a 32-bit digest over raw decoded RGBA pixel bytes
/// plus render-context metadata ([tag]).
Future<String> mirrorVisualSignature(
  Uint8List pngBytes, {
  String tag = '',
  WatchRegion? watchRegion,
}) async {
  final info = await inspectRenderedMirrorFrame(
    pngBytes,
    tag: tag,
    watchRegion: watchRegion,
    requireOpaqueBackground: false,
  );
  return info.signature;
}

/// Returns true if two frame signatures differ.
bool mirrorSignaturesDiffer(String? previous, String current) {
  if (previous == null || previous.isEmpty) return true;
  return previous != current;
}
