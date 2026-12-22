import 'dart:async';
import 'dart:convert';
import 'dart:ui' as ui;

import 'package:flutter/foundation.dart';
import 'package:flutter/services.dart';
import 'package:flutter_rust_bridge/flutter_rust_bridge_for_generated.dart';

import '../bridge/studio_bridge.dart';
import '../mock/studio_mocks.dart';
import '../rust/api.dart' as frb;
import '../rust/frb_generated.dart';
import 'mirror_store_document.dart';

export 'mirror_store_document.dart';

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

/// Persisted auto-mirror rule for either an Android notification package
/// (e.g., `com.dexcom.g7`) or a bound `AppWidgetHost` widget ID.
///
/// Supports one or more [targetDeviceKeys], tracking debounce timestamps per
/// target so a temporary failure on one tag never delays updates to another.
@immutable
class MirrorRule {
  MirrorRule({
    required this.id,
    required this.kind,
    required this.sourceId,
    required this.label,
    required List<String> targetDeviceKeys,
    this.enabled = true,
    this.minIntervalSeconds = 300,
    this.maxIntervalSeconds,
    this.watchRegion,
    this.privacyFilter = MirrorPrivacyFilter.full,
    this.autoContrast = false,
    this.algorithm = 'floyd_steinberg',
    this.refreshMode = 'full',
    this.fullRefreshEvery = 0,
    this.onlyOnUpdate = true,
    Map<String, int> lastSentByTargetMs = const {},
    Map<String, String> lastContentKeyByTarget = const {},
    Map<String, int> partialCountByTarget = const {},
    Map<String, int> lastFailedByTargetMs = const {},
    Map<String, int> failureCountByTarget = const {},
    Set<String> pendingTargets = const {},
    Map<String, int> retryAfterByTargetMs = const {},
    Map<String, int> heartbeatResolvedAtByTargetMs = const {},
    Map<String, int> checkpointVersionByTarget = const {},
    this.revision = 0,
  }) : targetDeviceKeys = List.unmodifiable(
         targetDeviceKeys.where((k) => k.isNotEmpty).toSet(),
       ),
       lastSentByTargetMs = Map.unmodifiable(lastSentByTargetMs),
       lastContentKeyByTarget = Map.unmodifiable(lastContentKeyByTarget),
       partialCountByTarget = Map.unmodifiable(partialCountByTarget),
       lastFailedByTargetMs = Map.unmodifiable(lastFailedByTargetMs),
       failureCountByTarget = Map.unmodifiable(failureCountByTarget),
       pendingTargets = Set.unmodifiable(pendingTargets),
       retryAfterByTargetMs = Map.unmodifiable(retryAfterByTargetMs),
       heartbeatResolvedAtByTargetMs = Map.unmodifiable(
         heartbeatResolvedAtByTargetMs,
       ),
       checkpointVersionByTarget = Map.unmodifiable(checkpointVersionByTarget);

  final String id;
  final MirrorRuleKind kind;
  final String sourceId;
  final String label;
  final List<String> targetDeviceKeys;
  final bool enabled;
  final int minIntervalSeconds;
  /// Optional max-age heartbeat in seconds. When set, pushes a fresh frame
  /// once this interval elapses even if the watched region did not change
  /// (e.g., refresh a Dexcom graph every 5m even when the reading stays flat).
  final int? maxIntervalSeconds;
  /// Optional normalized crop box whose pixels determine whether content
  /// changed. When `null`, compares the entire rendered frame.
  final WatchRegion? watchRegion;
  final MirrorPrivacyFilter privacyFilter;
  final bool autoContrast;
  final String algorithm;
  /// Preferred EPD refresh style (`full`, `fast`, `partial`, etc.).
  final String refreshMode;
  /// When [refreshMode] is not `'full'` and `fullRefreshEvery > 0`, promotes
  /// every `(fullRefreshEvery + 1)`-th update on a target to `'full'` to clear
  /// e-paper ghosting.
  final int fullRefreshEvery;
  /// When true, only pushes when source content/timestamp has changed since
  /// the last push to that target (avoids redundant e-paper flashes).
  final bool onlyOnUpdate;
  final Map<String, int> lastSentByTargetMs;
  final Map<String, String> lastContentKeyByTarget;
  final Map<String, int> partialCountByTarget;
  final Map<String, int> lastFailedByTargetMs;
  final Map<String, int> failureCountByTarget;
  /// Targets that received a push update during cooldown and should send the
  /// latest data as soon as [minIntervalSeconds] elapses.
  final Set<String> pendingTargets;
  final Map<String, int> retryAfterByTargetMs;
  final Map<String, int> heartbeatResolvedAtByTargetMs;
  final Map<String, int> checkpointVersionByTarget;

  /// Monotonic configuration revision incremented on user edits/toggles so
  /// stale in-flight background sends cannot resurrect or overwrite newer state.
  final int revision;

  static String notificationId(String packageName) => 'notif:$packageName';
  static String widgetId(int appWidgetId) => 'widget:$appWidgetId';
  static String layoutId(String boardId) => 'layout:$boardId';

  /// Latest send timestamp across all targets, if any.
  int? get lastSentAtMs {
    if (lastSentByTargetMs.isEmpty) return null;
    return lastSentByTargetMs.values.reduce((a, b) => a > b ? a : b);
  }

  MirrorRule copyWith({
    String? label,
    List<String>? targetDeviceKeys,
    bool? enabled,
    int? minIntervalSeconds,
    int? maxIntervalSeconds,
    bool clearMaxInterval = false,
    WatchRegion? watchRegion,
    bool clearWatchRegion = false,
    MirrorPrivacyFilter? privacyFilter,
    bool? autoContrast,
    String? algorithm,
    String? refreshMode,
    int? fullRefreshEvery,
    bool? onlyOnUpdate,
    Map<String, int>? lastSentByTargetMs,
    Map<String, String>? lastContentKeyByTarget,
    Map<String, int>? partialCountByTarget,
    Map<String, int>? lastFailedByTargetMs,
    Map<String, int>? failureCountByTarget,
    Set<String>? pendingTargets,
    Map<String, int>? retryAfterByTargetMs,
    Map<String, int>? heartbeatResolvedAtByTargetMs,
    Map<String, int>? checkpointVersionByTarget,
    int? revision,
  }) {
    return MirrorRule(
      id: id,
      kind: kind,
      sourceId: sourceId,
      label: label ?? this.label,
      targetDeviceKeys: targetDeviceKeys ?? this.targetDeviceKeys,
      enabled: enabled ?? this.enabled,
      minIntervalSeconds: minIntervalSeconds ?? this.minIntervalSeconds,
      maxIntervalSeconds: clearMaxInterval
          ? null
          : (maxIntervalSeconds ?? this.maxIntervalSeconds),
      watchRegion: clearWatchRegion
          ? null
          : (watchRegion ?? this.watchRegion),
      privacyFilter: privacyFilter ?? this.privacyFilter,
      autoContrast: autoContrast ?? this.autoContrast,
      algorithm: algorithm ?? this.algorithm,
      refreshMode: refreshMode ?? this.refreshMode,
      fullRefreshEvery: fullRefreshEvery ?? this.fullRefreshEvery,
      onlyOnUpdate: onlyOnUpdate ?? this.onlyOnUpdate,
      lastSentByTargetMs: lastSentByTargetMs ?? this.lastSentByTargetMs,
      lastContentKeyByTarget:
          lastContentKeyByTarget ?? this.lastContentKeyByTarget,
      partialCountByTarget: partialCountByTarget ?? this.partialCountByTarget,
      lastFailedByTargetMs: lastFailedByTargetMs ?? this.lastFailedByTargetMs,
      failureCountByTarget: failureCountByTarget ?? this.failureCountByTarget,
      pendingTargets: pendingTargets ?? this.pendingTargets,
      retryAfterByTargetMs: retryAfterByTargetMs ?? this.retryAfterByTargetMs,
      heartbeatResolvedAtByTargetMs:
          heartbeatResolvedAtByTargetMs ?? this.heartbeatResolvedAtByTargetMs,
      checkpointVersionByTarget:
          checkpointVersionByTarget ?? this.checkpointVersionByTarget,
      revision: revision ?? this.revision,
    );
  }

  /// Failure backoff duration in milliseconds for [failureCount]:
  /// `0 -> 0`, `1 -> 2m`, `2 -> 5m`, `3+ -> 15m`.
  static int backoffDurationMsForFailures(int failureCount) {
    if (failureCount <= 0) return 0;
    if (failureCount == 1) return 120 * 1000;
    if (failureCount == 2) return 300 * 1000;
    return 900 * 1000;
  }

  /// Remaining failure backoff milliseconds for [targetKey] at [nowMs].
  int remainingBackoffMs(String targetKey, int nowMs) {
    final count = failureCountByTarget[targetKey] ?? 0;
    final lastFail = lastFailedByTargetMs[targetKey];
    if (count <= 0 || lastFail == null) return 0;
    final backoffMs = backoffDurationMsForFailures(count);
    final rem = backoffMs - (nowMs - lastFail);
    return rem > 0 ? rem : 0;
  }

  /// Effective heartbeat interval in ms, guaranteed `>= minIntervalSeconds` so
  /// a heartbeat can never be overdue while the target is still in cooldown.
  int? _effectiveHeartbeatMs() {
    final maxSec = maxIntervalSeconds;
    if (maxSec == null || maxSec < 30) return null;
    final minMs = minIntervalSeconds.clamp(10, 86400) * 1000;
    final maxMs = maxSec.clamp(30, 86400) * 1000;
    return maxMs >= minMs ? maxMs : minMs;
  }

  /// Returns true when [maxIntervalSeconds] is configured and [targetKey] has
  /// gone at least `max(maxIntervalSeconds, minIntervalSeconds)` since the
  /// later of its last send and last heartbeat resolution (matching Rust).
  bool isHeartbeatDue(String targetKey, int nowMs) {
    final effMaxMs = _effectiveHeartbeatMs();
    if (effMaxMs == null) return false;
    final last = lastSentByTargetMs[targetKey];
    if (last == null) return false;
    final resolved = heartbeatResolvedAtByTargetMs[targetKey];
    final anchor = (resolved != null && resolved > last) ? resolved : last;
    return nowMs - anchor >= effMaxMs;
  }

  /// Remaining milliseconds until the next heartbeat for [targetKey], or `null`
  /// if heartbeat is disabled or [targetKey] has never been sent.
  int? remainingHeartbeatMs(String targetKey, int nowMs) {
    final effMaxMs = _effectiveHeartbeatMs();
    if (effMaxMs == null) return null;
    final last = lastSentByTargetMs[targetKey];
    if (last == null) return null;
    final resolved = heartbeatResolvedAtByTargetMs[targetKey];
    final anchor = (resolved != null && resolved > last) ? resolved : last;
    final rem = effMaxMs - (nowMs - anchor);
    return rem > 0 ? rem : 0;
  }

  /// Effective refresh mode for [targetKey], always promoting the first send
  /// to `'full'` to establish a clean display baseline, and promoting again
  /// once [fullRefreshEvery] consecutive non-full refreshes have elapsed.
  String effectiveRefreshModeFor(String targetKey) {
    if (refreshMode == 'full') return 'full';
    if ((lastSentByTargetMs[targetKey] ?? 0) <= 0) return 'full';
    if (fullRefreshEvery <= 0) return refreshMode;
    final count = partialCountByTarget[targetKey] ?? 0;
    return count >= fullRefreshEvery ? 'full' : refreshMode;
  }

  /// Returns remaining cooldown milliseconds for [targetKey] at [nowMs] (`0` if ready).
  int remainingCooldownMs(String targetKey, int nowMs) {
    final last = lastSentByTargetMs[targetKey];
    if (last == null) return 0;
    final minMs = minIntervalSeconds.clamp(10, 86400) * 1000;
    final remaining = minMs - (nowMs - last);
    return remaining > 0 ? remaining : 0;
  }

  /// Smallest positive cooldown across all pending targets, or `null` if none.
  int? nextPendingDelayMs(int nowMs) {
    if (!enabled || pendingTargets.isEmpty) return null;
    int? soonest;
    for (final key in pendingTargets) {
      if (!targetDeviceKeys.contains(key)) continue;
      final rem = remainingCooldownMs(key, nowMs);
      if (soonest == null || rem < soonest) soonest = rem;
    }
    return soonest;
  }

  /// Checks whether [contentKey] differs meaningfully from the last sent value
  /// for [targetKey] (using perceptual diff for `vsig:` signatures).
  bool hasNewContentFor(String targetKey, String? contentKey) {
    if (!onlyOnUpdate || contentKey == null || contentKey.isEmpty) return true;
    return mirrorSignaturesDiffer(
      lastContentKeyByTarget[targetKey],
      contentKey,
    );
  }

  /// Remaining persisted retry floor (e.g., 5 s invalid-frame deferral) for [targetKey].
  int remainingRetryFloorMs(String targetKey, int nowMs) {
    final retryAt = retryAfterByTargetMs[targetKey];
    if (retryAt == null || retryAt <= nowMs) return 0;
    return retryAt - nowMs;
  }

  /// Returns all configured target keys whose debounce interval, failure
  /// backoff, and retry floor have elapsed at [nowMs].
  List<String> dueTargets(int nowMs) {
    if (!enabled || targetDeviceKeys.isEmpty) return const [];
    final minMs = minIntervalSeconds.clamp(10, 86400) * 1000;
    return targetDeviceKeys
        .where((key) {
          if (remainingBackoffMs(key, nowMs) > 0) return false;
          if (remainingRetryFloorMs(key, nowMs) > 0) return false;
          final last = lastSentByTargetMs[key];
          return last == null || nowMs - last >= minMs;
        })
        .toList(growable: false);
  }

  /// Returns `true` iff this rule is enabled and at least one target is due.
  bool isDue(int nowMs) => dueTargets(nowMs).isNotEmpty;

  /// Returns `true` iff [targetKey] is configured on this rule and due at [nowMs].
  bool isTargetDue(String targetKey, int nowMs) {
    if (!enabled || !targetDeviceKeys.contains(targetKey)) return false;
    if (remainingBackoffMs(targetKey, nowMs) > 0) return false;
    if (remainingRetryFloorMs(targetKey, nowMs) > 0) return false;
    final last = lastSentByTargetMs[targetKey];
    if (last == null) return true;
    final minMs = minIntervalSeconds.clamp(10, 86400) * 1000;
    return nowMs - last >= minMs;
  }

  Map<String, Object?> toJson() => {
    'id': id,
    'kind': kind.name,
    'sourceId': sourceId,
    'label': label,
    'targetDeviceKeys': targetDeviceKeys,
    'enabled': enabled,
    'minIntervalSeconds': minIntervalSeconds,
    if (maxIntervalSeconds != null) 'maxIntervalSeconds': maxIntervalSeconds,
    if (watchRegion != null) 'watchRegion': watchRegion!.toJson(),
    'privacyFilter': privacyFilter.name,
    'autoContrast': autoContrast,
    'algorithm': algorithm,
    'refreshMode': refreshMode,
    if (fullRefreshEvery > 0) 'fullRefreshEvery': fullRefreshEvery,
    'onlyOnUpdate': onlyOnUpdate,
    'lastSentByTargetMs': lastSentByTargetMs,
    'lastContentKeyByTarget': lastContentKeyByTarget,
    if (partialCountByTarget.isNotEmpty)
      'partialCountByTarget': partialCountByTarget,
    if (lastFailedByTargetMs.isNotEmpty)
      'lastFailedByTargetMs': lastFailedByTargetMs,
    if (failureCountByTarget.isNotEmpty)
      'failureCountByTarget': failureCountByTarget,
    'pendingTargets': pendingTargets.toList(growable: false),
    'revision': revision,
  };

  factory MirrorRule.fromJson(Map<String, Object?> json) {
    final kindStr = json['kind'] as String? ?? 'notification';
    final privacyStr = json['privacyFilter'] as String? ?? 'full';

    final targets = <String>[];
    final rawList = json['targetDeviceKeys'];
    if (rawList is List<Object?>) {
      for (final entry in rawList) {
        if (entry is String && entry.isNotEmpty) {
          targets.add(entry);
        }
      }
    } else if (json['targetDeviceKey'] is String) {
      // Backwards-compatible migration from single-target JSON.
      final single = json['targetDeviceKey'] as String;
      if (single.isNotEmpty) targets.add(single);
    }

    final sentMap = <String, int>{};
    final rawSent = json['lastSentByTargetMs'];
    if (rawSent is Map<String, Object?>) {
      for (final entry in rawSent.entries) {
        if (entry.value is num) {
          sentMap[entry.key] = (entry.value as num).toInt();
        }
      }
    } else if (json['lastSentAtMs'] is num && targets.isNotEmpty) {
      final legacyTs = (json['lastSentAtMs'] as num).toInt();
      sentMap[targets.first] = legacyTs;
    }

    final contentMap = <String, String>{};
    final rawContent = json['lastContentKeyByTarget'];
    if (rawContent is Map<String, Object?>) {
      for (final entry in rawContent.entries) {
        if (entry.value is String) {
          contentMap[entry.key] = entry.value as String;
        }
      }
    }

    final pending = <String>{};
    final rawPending = json['pendingTargets'];
    if (rawPending is List<Object?>) {
      for (final entry in rawPending) {
        if (entry is String && entry.isNotEmpty) pending.add(entry);
      }
    }

    final partialMap = <String, int>{};
    final rawPartial = json['partialCountByTarget'];
    if (rawPartial is Map<String, Object?>) {
      for (final entry in rawPartial.entries) {
        if (entry.value is num) {
          partialMap[entry.key] = (entry.value as num).toInt().clamp(0, 10000);
        }
      }
    }

    final failedMap = <String, int>{};
    final rawFailed = json['lastFailedByTargetMs'];
    if (rawFailed is Map<String, Object?>) {
      for (final entry in rawFailed.entries) {
        if (entry.value is num) {
          failedMap[entry.key] = (entry.value as num).toInt();
        }
      }
    }

    final failCountMap = <String, int>{};
    final rawFailCount = json['failureCountByTarget'];
    if (rawFailCount is Map<String, Object?>) {
      for (final entry in rawFailCount.entries) {
        if (entry.value is num) {
          failCountMap[entry.key] = (entry.value as num).toInt().clamp(0, 100);
        }
      }
    }

    final retryMap = <String, int>{};
    final rawRetry = json['retryAfterByTargetMs'];
    if (rawRetry is Map<String, Object?>) {
      for (final entry in rawRetry.entries) {
        if (entry.value is num) {
          retryMap[entry.key] = (entry.value as num).toInt();
        }
      }
    }

    final hbResolvedMap = <String, int>{};
    final rawHbResolved = json['heartbeatResolvedAtByTargetMs'];
    if (rawHbResolved is Map<String, Object?>) {
      for (final entry in rawHbResolved.entries) {
        if (entry.value is num) {
          hbResolvedMap[entry.key] = (entry.value as num).toInt();
        }
      }
    }

    final cpMap = <String, int>{};
    final rawCp = json['checkpointVersionByTarget'];
    if (rawCp is Map<String, Object?>) {
      for (final entry in rawCp.entries) {
        if (entry.value is num) {
          cpMap[entry.key] = (entry.value as num).toInt();
        }
      }
    }

    final rawMaxSec = (json['maxIntervalSeconds'] as num?)?.toInt();
    final maxSec = (rawMaxSec != null && rawMaxSec >= 30)
        ? rawMaxSec.clamp(30, 86400)
        : null;

    return MirrorRule(
      id: (json['id'] as String?) ?? '',
      kind: switch (kindStr) {
        'widget' => MirrorRuleKind.widget,
        'layout' => MirrorRuleKind.layout,
        _ => MirrorRuleKind.notification,
      },
      sourceId: (json['sourceId'] as String?) ?? '',
      label: (json['label'] as String?) ?? 'Rule',
      targetDeviceKeys: targets,
      enabled: (json['enabled'] as bool?) ?? true,
      minIntervalSeconds: ((json['minIntervalSeconds'] as num?)?.toInt() ?? 300)
          .clamp(10, 86400),
      maxIntervalSeconds: maxSec,
      watchRegion: WatchRegion.fromJson(json['watchRegion']),
      privacyFilter: MirrorPrivacyFilter.values.firstWhere(
        (p) => p.name == privacyStr,
        orElse: () => MirrorPrivacyFilter.icon,
      ),
      autoContrast: (json['autoContrast'] as bool?) ?? false,
      algorithm: (json['algorithm'] as String?) ?? 'floyd_steinberg',
      refreshMode: (json['refreshMode'] as String?) ?? 'full',
      fullRefreshEvery: ((json['fullRefreshEvery'] as num?)?.toInt() ?? 0)
          .clamp(0, 100),
      onlyOnUpdate: (json['onlyOnUpdate'] as bool?) ?? true,
      lastSentByTargetMs: sentMap,
      lastContentKeyByTarget: contentMap,
      partialCountByTarget: partialMap,
      lastFailedByTargetMs: failedMap,
      failureCountByTarget: failCountMap,
      pendingTargets: pending,
      retryAfterByTargetMs: retryMap,
      heartbeatResolvedAtByTargetMs: hbResolvedMap,
      checkpointVersionByTarget: cpMap,
      revision: (json['revision'] as num?)?.toInt() ?? 0,
    );
  }
}

/// Outcome of resolving Android's single typed bootstrap payload (`OD-145`).
enum MirrorBootstrapStatus { ready, unsupported, error }

@immutable
class MirrorBootstrapResult {
  const MirrorBootstrapResult.ready({
    required this.storePath,
    this.legacyRulesJson,
    this.legacyPolicyJson,
    this.legacyLayoutsJson,
  }) : status = MirrorBootstrapStatus.ready,
       errorMessage = null;

  const MirrorBootstrapResult.unsupported()
    : status = MirrorBootstrapStatus.unsupported,
      storePath = null,
      legacyRulesJson = null,
      legacyPolicyJson = null,
      legacyLayoutsJson = null,
      errorMessage = null;

  const MirrorBootstrapResult.error(this.errorMessage)
    : status = MirrorBootstrapStatus.error,
      storePath = null,
      legacyRulesJson = null,
      legacyPolicyJson = null,
      legacyLayoutsJson = null;

  final MirrorBootstrapStatus status;
  final String? storePath;
  final String? legacyRulesJson;
  final String? legacyPolicyJson;
  final String? legacyLayoutsJson;
  final String? errorMessage;
}

/// One identifier-only package change entry read from Android's durable
/// `MirrorDemandInbox` (`OD-146`). Contains zero notification text or images.
@immutable
class MirrorDemandInboxEntry {
  const MirrorDemandInboxEntry({
    required this.packageName,
    required this.changeKind,
    required this.eventNumber,
    this.captureVersion = 0,
    this.observedAtMs = 0,
  });

  final String packageName;
  final String changeKind;
  final int eventNumber;
  final int captureVersion;
  final int observedAtMs;

  Map<String, Object?> toRustEntryJson() => {
    'packageName': packageName,
    'changeKind': changeKind,
    'eventNumber': eventNumber,
  };

  static MirrorDemandInboxEntry? fromMap(Object? raw) {
    if (raw is! Map<Object?, Object?>) return null;
    final pkg = raw['packageName'];
    final ev = raw['eventNumber'];
    if (pkg is! String || pkg.isEmpty || ev is! num) return null;
    final kind = raw['changeKind'] as String? ?? 'updated';
    return MirrorDemandInboxEntry(
      packageName: pkg,
      changeKind: kind,
      eventNumber: ev.toInt(),
      captureVersion: (raw['captureVersion'] as num?)?.toInt() ?? 0,
      observedAtMs: (raw['observedAtMs'] as num?)?.toInt() ?? 0,
    );
  }
}

/// Snapshot of Android's durable native demand inbox (`OD-146`).
@immutable
class MirrorDemandInboxSnapshot {
  const MirrorDemandInboxSnapshot({
    required this.epoch,
    this.rescanRequired = false,
    this.rescanEventNumber = 0,
    this.entries = const [],
  });

  final String epoch;
  final bool rescanRequired;
  final int rescanEventNumber;
  final List<MirrorDemandInboxEntry> entries;

  bool get isEmpty => !rescanRequired && entries.isEmpty;

  static MirrorDemandInboxSnapshot? fromMap(Map<Object?, Object?>? raw) {
    if (raw == null) return null;
    final epoch = raw['epoch'];
    if (epoch is! String || epoch.isEmpty) return null;
    final rescanRequired = (raw['rescanRequired'] as bool?) ?? false;
    final rescanEventNumber = (raw['rescanEventNumber'] as num?)?.toInt() ?? 0;
    final rawEntries = raw['entries'];
    final entries = <MirrorDemandInboxEntry>[];
    if (rawEntries is List<Object?>) {
      for (final item in rawEntries) {
        final parsed = MirrorDemandInboxEntry.fromMap(item);
        if (parsed != null) entries.add(parsed);
      }
    }
    return MirrorDemandInboxSnapshot(
      epoch: epoch,
      rescanRequired: rescanRequired,
      rescanEventNumber: rescanEventNumber,
      entries: List.unmodifiable(entries),
    );
  }
}

/// Persistence adapter for [MirrorRuleStore].
abstract class MirrorRulePersistence {
  Future<String?> loadJson();
  Future<void> saveJson(String json);
  Future<String?> loadPolicyJson() async => null;
  Future<void> savePolicyJson(String json) async {}
  /// Optional atomic mutation hook for cross-engine/native owners (e.g.
  /// Android `SharedPreferences` synchronized in Kotlin). Returns the updated
  /// full rules JSON if handled natively, or `null` to fall back to the
  /// in-process serialized load-modify-save path.
  Future<String?> mutateNative(Map<String, Object?> op) async => null;

  /// Optional path to the single versioned Rust `mirror_state_v1.json` file
  /// (`OD-145`). When non-null, [MirrorRuleStore] delegates all transitions,
  /// claims, and wake-plan projection to Rust's single-writer store.
  Future<String?> getMirrorStatePath() async => null;

  /// Typed single-call bootstrap distinguishing unsupported hosts (e.g., tests
  /// and desktop), absent legacy keys, and channel read errors (`OD-145` #6).
  Future<MirrorBootstrapResult> loadBootstrap() async {
    final path = await getMirrorStatePath();
    if (path == null || path.isEmpty) {
      return const MirrorBootstrapResult.unsupported();
    }
    return MirrorBootstrapResult.ready(
      storePath: path,
      legacyRulesJson: await loadJson(),
      legacyPolicyJson: await loadPolicyJson(),
    );
  }

  /// Notifies the host OS scheduler to reconcile from the latest committed
  /// `mirror_state_v1.json` after a Rust commit succeeds.
  Future<void> reconcileMirrorSchedule(int stateGeneration) async {}

  /// Reads the current durable native demand inbox snapshot (`OD-146`), or
  /// returns `null` on platforms without a native notification inbox.
  Future<MirrorDemandInboxSnapshot?> readDemandInbox() async => null;

  /// Conditionally acknowledges imported demand inbox entries ONLY AFTER Rust
  /// has durably committed them (`OD-146`).
  Future<void> ackDemandInbox({
    required String epoch,
    required Map<String, int> ackedEntries,
    required int ackedRescanEventNumber,
  }) async {}
}

class MethodChannelMirrorRulePersistence implements MirrorRulePersistence {
  MethodChannelMirrorRulePersistence({
    MethodChannel? channel,
    bool? requireNativeBootstrap,
  }) : _channel =
           channel ?? const MethodChannel('org.opendisplay.studio/device_store'),
       requireNativeBootstrap =
           requireNativeBootstrap ??
           (!kIsWeb && defaultTargetPlatform == TargetPlatform.android);

  final MethodChannel _channel;

  /// When `true` (Android production), a missing `loadMirrorBootstrap` handler
  /// fails closed as a retryable error rather than activating legacy fallback
  /// (`OD-145` #6).
  final bool requireNativeBootstrap;

  @override
  Future<String?> loadJson() async {
    try {
      return await _channel.invokeMethod<String>('loadMirrorRules');
    } on MissingPluginException {
      return null;
    } on PlatformException {
      return null;
    }
  }

  @override
  Future<void> saveJson(String json) async {
    try {
      await _channel.invokeMethod<bool>('saveMirrorRules', {'json': json});
    } on MissingPluginException {
      // Non-Android / unit test host.
    } on PlatformException {
      // Best-effort persistence.
    }
  }

  @override
  Future<String?> loadPolicyJson() async {
    try {
      return await _channel.invokeMethod<String>('loadMirrorPolicy');
    } on MissingPluginException {
      return null;
    } on PlatformException {
      return null;
    }
  }

  @override
  Future<void> savePolicyJson(String json) async {
    try {
      await _channel.invokeMethod<bool>('saveMirrorPolicy', {'json': json});
    } on MissingPluginException {
      // Non-Android / unit test host.
    } on PlatformException {
      // Best-effort persistence.
    }
  }

  @override
  Future<String?> mutateNative(Map<String, Object?> op) async {
    try {
      return await _channel.invokeMethod<String>('mutateMirrorRule', op);
    } on MissingPluginException {
      return null;
    } on PlatformException {
      return null;
    }
  }

  @override
  Future<String?> getMirrorStatePath() async {
    try {
      return await _channel.invokeMethod<String>('getMirrorStatePath');
    } on MissingPluginException {
      return null;
    } on PlatformException {
      return null;
    }
  }

  @override
  Future<MirrorBootstrapResult> loadBootstrap() async {
    try {
      final raw = await _channel.invokeMethod<Map<Object?, Object?>>(
        'loadMirrorBootstrap',
      );
      if (raw == null) {
        return const MirrorBootstrapResult.error(
          'Android bootstrap returned null payload',
        );
      }
      final storePath = raw['storePath'];
      if (storePath is! String || storePath.isEmpty) {
        return const MirrorBootstrapResult.error(
          'Android bootstrap missing storePath',
        );
      }
      final legacyRules = raw['legacyRulesJson'];
      final legacyPolicy = raw['legacyPolicyJson'];
      final legacyLayouts = raw['legacyLayoutsJson'];
      if ((legacyRules != null && legacyRules is! String) ||
          (legacyPolicy != null && legacyPolicy is! String) ||
          (legacyLayouts != null && legacyLayouts is! String)) {
        return const MirrorBootstrapResult.error(
          'Android bootstrap returned non-string legacy field',
        );
      }
      return MirrorBootstrapResult.ready(
        storePath: storePath,
        legacyRulesJson: legacyRules as String?,
        legacyPolicyJson: legacyPolicy as String?,
        legacyLayoutsJson: legacyLayouts as String?,
      );
    } on MissingPluginException {
      if (requireNativeBootstrap) {
        return const MirrorBootstrapResult.error(
          'Missing Android loadMirrorBootstrap handler',
        );
      }
      return const MirrorBootstrapResult.unsupported();
    } on PlatformException catch (err) {
      return MirrorBootstrapResult.error(
        'bootstrap PlatformException(${err.code}): ${err.message}',
      );
    } catch (err) {
      return MirrorBootstrapResult.error('bootstrap error: $err');
    }
  }

  @override
  Future<void> reconcileMirrorSchedule(int stateGeneration) async {
    try {
      await _channel.invokeMethod<bool>('reconcileMirrorSchedule', {
        'stateGeneration': stateGeneration,
      });
    } on MissingPluginException {
      // Non-Android / unit test host.
    } on PlatformException {
      // Best-effort reconciliation.
    }
  }

  @override
  Future<MirrorDemandInboxSnapshot?> readDemandInbox() async {
    try {
      final raw = await _channel.invokeMethod<Map<Object?, Object?>>(
        'readMirrorDemandInbox',
      );
      return MirrorDemandInboxSnapshot.fromMap(raw);
    } on MissingPluginException {
      return null;
    } on PlatformException {
      return null;
    }
  }

  @override
  Future<void> ackDemandInbox({
    required String epoch,
    required Map<String, int> ackedEntries,
    required int ackedRescanEventNumber,
  }) async {
    try {
      await _channel.invokeMethod<bool>('ackMirrorDemandInbox', {
        'epoch': epoch,
        'ackedEntries': ackedEntries,
        'ackedRescanEventNumber': ackedRescanEventNumber,
      });
    } on MissingPluginException {
      // Non-Android / unit test host.
    } on PlatformException {
      // Unacked entries stay durable and will be idempotently re-imported.
    }
  }
}

/// Active Rust-authorized delivery claim returned by `OD-145` `claimAttempt`.
@immutable
class MirrorAttemptClaim {
  const MirrorAttemptClaim({
    required this.attemptId,
    required this.ruleId,
    required this.targetKey,
    required this.ruleRevision,
    required this.policyGeneration,
    required this.boardGeneration,
    required this.sourceSeq,
    required this.checkpointVersion,
    this.heartbeatDue = false,
    this.nextHeartbeatAtMs,
    this.boardJson,
  });

  final int attemptId;
  final String ruleId;
  final String targetKey;
  final int ruleRevision;
  final int policyGeneration;
  final int boardGeneration;
  final int sourceSeq;
  final int checkpointVersion;
  final bool heartbeatDue;
  final int? nextHeartbeatAtMs;
  final Map<String, Object?>? boardJson;

  factory MirrorAttemptClaim.fromJson(Map<String, Object?> json) {
    final rawBoard = json['boardJson'];
    return MirrorAttemptClaim(
      attemptId: (json['attemptId'] as num).toInt(),
      ruleId: json['ruleId'] as String,
      targetKey: json['targetKey'] as String,
      ruleRevision: (json['ruleRevision'] as num).toInt(),
      policyGeneration: (json['policyGeneration'] as num).toInt(),
      boardGeneration: (json['boardGeneration'] as num).toInt(),
      sourceSeq: (json['sourceSeq'] as num).toInt(),
      checkpointVersion: (json['checkpointVersion'] as num).toInt(),
      heartbeatDue: (json['heartbeatDue'] as bool?) ?? false,
      nextHeartbeatAtMs: (json['nextHeartbeatAtMs'] as num?)?.toInt(),
      boardJson: rawBoard is Map<String, Object?> ? rawBoard : null,
    );
  }
}

/// Typed result of attempting an automatic or manual Rust delivery claim.
@immutable
class MirrorClaimOutcome {
  const MirrorClaimOutcome({
    this.claim,
    this.deferredUntilMs,
    this.rejectionReason,
  });

  final MirrorAttemptClaim? claim;
  final int? deferredUntilMs;
  final String? rejectionReason;
}

/// Stores and debounces persistent multi-target notification and AppWidget
/// auto-mirror rules. When backed by a Rust `mirror_state_v1.json` store path
/// Closed engine lifecycle algebra for [MirrorRuleStore] (`OD-161` item 4).
///
/// Exhaustive `switch` checks enforce at compile time that fail-closed and
/// bootstrap-error states never fall back to legacy JSON writes, and that
/// [_EngineRustReady] always carries a non-null store path.
sealed class _MirrorStoreEngine {
  const _MirrorStoreEngine();
}

final class _EnginePending extends _MirrorStoreEngine {
  const _EnginePending({this.storePath});
  final String? storePath;
}

final class _EngineRustReady extends _MirrorStoreEngine {
  const _EngineRustReady(this.storePath);
  final String storePath;
}

final class _EngineUnsupportedLegacy extends _MirrorStoreEngine {
  const _EngineUnsupportedLegacy();
}

final class _EngineBootstrapError extends _MirrorStoreEngine {
  const _EngineBootstrapError({this.storePath});
  final String? storePath;
}

final class _EngineFailedClosed extends _MirrorStoreEngine {
  const _EngineFailedClosed();
}

/// Single-writer mirror rule store (`OD-145`, `OD-161`).
///
/// Implements narrow [MirrorRuleReader], [MirrorRuleEditor], and
/// [MirrorAttemptStore] surfaces over one authoritative state owner, delegating
/// all state transitions, claims, and wake-plan projection to Rust off the UI thread.
class MirrorRuleStore extends ChangeNotifier
    implements MirrorRuleReader, MirrorRuleEditor, MirrorAttemptStore {
  MirrorRuleStore({
    MirrorRulePersistence? persistence,
    String? rustStorePath,
    int Function()? clockMs,
  }) : _persistence = persistence ?? MethodChannelMirrorRulePersistence(),
       _engine = _EnginePending(storePath: rustStorePath),
       _clockMs = clockMs ?? (() => DateTime.now().millisecondsSinceEpoch);

  final MirrorRulePersistence _persistence;
  final int Function() _clockMs;
  _MirrorStoreEngine _engine;
  int _stateGeneration = -1;
  int _policyGeneration = 0;
  MirrorPolicy _cachedPolicy = const MirrorPolicy();
  int? _nextGlobalWakeAtMs;
  final Map<String, MirrorRule> _rules = {};
  final Map<String, Map<String, Object?>> _boardsJson = {};
  final Map<String, int> _boardGenerations = {};
  bool _loaded = false;
  bool _disposed = false;

  bool get _isPermanentlyFailedClosed => _engine is _EngineFailedClosed;
  bool get _allowsLegacyFallback => _engine is _EngineUnsupportedLegacy;
  String? get _activeRustPath => switch (_engine) {
    _EngineRustReady(:final storePath) => storePath,
    _ => null,
  };

  @override
  bool get isLoaded => _loaded;
  @override
  bool get isFailedClosed =>
      _engine is _EngineFailedClosed || _engine is _EngineBootstrapError;
  @override
  bool get usesRustEngine => switch (_engine) {
    _EngineRustReady() => true,
    _EnginePending(:final storePath) =>
      storePath != null && storePath.isNotEmpty,
    _EngineUnsupportedLegacy() ||
    _EngineBootstrapError() ||
    _EngineFailedClosed() => false,
  };
  @override
  int get stateGeneration => _stateGeneration;
  @override
  int get policyGeneration => _policyGeneration;
  @override
  MirrorPolicy get currentPolicy => _cachedPolicy;
  @override
  int? get nextGlobalWakeAtMs => _nextGlobalWakeAtMs;
  @override
  List<MirrorRule> get rules => _rules.values.toList(growable: false);
  Map<String, Map<String, Object?>> get committedBoardsJson =>
      Map.unmodifiable(_boardsJson);
  int boardGenerationFor(String boardId) => _boardGenerations[boardId] ?? 0;

  final Map<String, int> _localDemandSeq = <String, int>{};

  @override
  MirrorRule? ruleForId(String id) => _rules[id];

  /// Monotonic local demand sequence for [id] in the non-Rust test/fallback
  /// path so an old completion cannot clear newer pending demand.
  int demandSeqForRule(String id) => _localDemandSeq[id] ?? 0;

  MirrorRule? ruleForNotification(String packageName) =>
      _rules[MirrorRule.notificationId(packageName)];

  MirrorRule? ruleForWidget(int appWidgetId) =>
      _rules[MirrorRule.widgetId(appWidgetId)];

  void _safeNotify() {
    if (!_disposed) {
      notifyListeners();
    }
  }

  void _applyRulesJson(String? raw) {
    _rules.clear();
    if (raw != null && raw.isNotEmpty) {
      try {
        final decoded = jsonDecode(raw);
        if (decoded is List<Object?>) {
          for (final item in decoded) {
            if (item is Map<String, Object?>) {
              final rule = MirrorRule.fromJson(item);
              if (rule.id.isNotEmpty && rule.sourceId.isNotEmpty) {
                _rules[rule.id] = rule;
              }
            }
          }
        }
      } catch (_) {
        // Ignore corrupt stored JSON rather than crashing startup.
      }
    }
  }

  Future<void> _reloadIntoMap() async {
    final raw = await _persistence.loadJson();
    if (_disposed) return;
    _applyRulesJson(raw);
  }

  static final Expando<Future<void>> _persistenceLocks = Expando<Future<void>>();
  static Future<void> _methodChannelLock = Future<void>.value();

  Future<T> _withPersistenceLock<T>(Future<T> Function() action) {
    final isMethodChannel = _persistence is MethodChannelMirrorRulePersistence;
    final prev = isMethodChannel
        ? _methodChannelLock
        : (_persistenceLocks[_persistence] ?? Future<void>.value());
    final completer = Completer<void>();
    final next = completer.future;
    if (isMethodChannel) {
      _methodChannelLock = next;
    } else {
      _persistenceLocks[_persistence] = next;
    }
    return prev
        .catchError((_) {})
        .then((_) => action())
        .whenComplete(() {
          if (!completer.isCompleted) completer.complete();
        });
  }

  @visibleForTesting
  void applyCommittedDocumentForTesting(Map<String, Object?> doc) =>
      _applyCommittedRustDocument(doc);

  void _applyCommittedRustDocument(Map<String, Object?> doc) {
    final decoded = CommittedMirrorDocument.tryDecode(doc);
    if (decoded == null) return;
    _publishCommittedDocument(decoded);
  }

  void _publishCommittedDocument(CommittedMirrorDocument doc) {
    // Monotonic generation guard: reversed/stale publication cannot resurrect old state.
    if (doc.stateGeneration < _stateGeneration) return;
    _stateGeneration = doc.stateGeneration;
    _nextGlobalWakeAtMs = doc.nextGlobalWakeAtMs;
    if (doc.policyGeneration != null) {
      _policyGeneration = doc.policyGeneration!;
    }
    if (doc.policy != null) {
      _cachedPolicy = doc.policy!;
    }
    _boardsJson
      ..clear()
      ..addAll(doc.boardsJson);
    _boardGenerations
      ..clear()
      ..addAll(doc.boardGenerations);
    _rules
      ..clear()
      ..addAll(doc.rules);
  }

  void _enterFailClosed({required bool retryable, String? storePath}) {
    _engine = retryable
        ? _EngineBootstrapError(storePath: storePath)
        : const _EngineFailedClosed();
    _cachedPolicy = const MirrorPolicy(
      notificationsEnabled: false,
      widgetsEnabled: false,
      privacyFilter: MirrorPrivacyFilter.icon,
    );
    _rules.clear();
    _boardsJson.clear();
  }

  Future<bool> _ensureRustReady() async {
    final String? seededPath;
    switch (_engine) {
      case _EngineFailedClosed() || _EngineUnsupportedLegacy():
        return false;
      case _EngineRustReady():
        return true;
      case _EnginePending(:final storePath) ||
          _EngineBootstrapError(:final storePath):
        seededPath = storePath;
    }

    String? resolvedPath = seededPath;
    String? legacyRules;
    String? legacyPolicy;
    String? legacyLayouts;

    if (resolvedPath == null || resolvedPath.isEmpty) {
      final boot = await _persistence.loadBootstrap();
      switch (boot.status) {
        case MirrorBootstrapStatus.unsupported:
          _engine = const _EngineUnsupportedLegacy();
          return false;
        case MirrorBootstrapStatus.error:
          // Fail closed on Android channel error; leave migration incomplete so
          // a subsequent load can retry without falling back to legacy writes!
          _enterFailClosed(retryable: true);
          return false;
        case MirrorBootstrapStatus.ready:
          resolvedPath = boot.storePath;
          legacyRules = boot.legacyRulesJson;
          legacyPolicy = boot.legacyPolicyJson;
          legacyLayouts = boot.legacyLayoutsJson;
      }
    } else {
      legacyRules = await _persistence.loadJson();
      legacyPolicy = await _persistence.loadPolicyJson();
    }

    if (resolvedPath == null || resolvedPath.isEmpty) {
      _enterFailClosed(retryable: true);
      return false;
    }
    try {
      if (!RustLib.instance.initialized) {
        await ensureRustLibInitialized();
      }
      final rawDoc = await frb.mirrorStoreInit(
        storePath: resolvedPath,
        legacyRulesJson: legacyRules,
        legacyPolicyJson: legacyPolicy,
        legacyLayoutsJson: legacyLayouts,
        nowMs: PlatformInt64Util.from(_clockMs()),
      );
      _engine = _EngineRustReady(resolvedPath);
      if (_disposed) return true;
      final decoded = jsonDecode(rawDoc);
      if (decoded is Map<String, Object?>) {
        _applyCommittedRustDocument(decoded);
        unawaited(_persistence.reconcileMirrorSchedule(_stateGeneration));
      }
      return true;
    } catch (_) {
      // Fail closed on corrupt on-disk state, unsupported future schema, or
      // native library load failure when a durable Rust store path is active.
      _enterFailClosed(retryable: false);
      return false;
    }
  }

  Future<bool> _refreshRustSnapshot() async {
    final path = _activeRustPath;
    if (path == null || !RustLib.instance.initialized) {
      return false;
    }
    final rawDoc = await frb.mirrorStoreSnapshot(
      storePath: path,
      nowMs: PlatformInt64Util.from(_clockMs()),
    );
    if (_disposed) return true;
    final decoded = jsonDecode(rawDoc);
    if (decoded is Map<String, Object?>) {
      _applyCommittedRustDocument(decoded);
    }
    return true;
  }

  Future<Map<String, Object?>?> _runRustOp(Map<String, Object?> op) async {
    if (_isPermanentlyFailedClosed) {
      throw StateError('Mirror store is failed-closed');
    }
    final path = _activeRustPath;
    if (path == null || !RustLib.instance.initialized) {
      return null;
    }
    final rawRes = await frb.mirrorStoreMutate(
      storePath: path,
      opJson: jsonEncode(op),
      nowMs: PlatformInt64Util.from(_clockMs()),
    );
    if (_disposed) return null;
    final decoded = jsonDecode(rawRes);
    if (decoded is! Map<String, Object?>) return null;
    final doc = decoded['document'];
    if (doc is Map<String, Object?>) {
      _applyCommittedRustDocument(doc);
      _loaded = true;
      _safeNotify();
      unawaited(_persistence.reconcileMirrorSchedule(_stateGeneration));
    }
    return decoded;
  }

  Future<void> load() => _withPersistenceLock(() async {
    final wasInitialized = _engine is _EngineRustReady;
    if (await _ensureRustReady()) {
      if (wasInitialized) {
        try {
          await _refreshRustSnapshot();
        } catch (_) {
          // Keep last valid snapshot if transient read fails.
        }
      }
      if (_disposed) return;
      _loaded = true;
      _safeNotify();
      return;
    }
    if (isFailedClosed) {
      if (_disposed) return;
      _loaded = true;
      _safeNotify();
      return;
    }
    await _reloadIntoMap();
    if (_disposed) return;
    _loaded = true;
    _safeNotify();
  });

  /// Loads the persisted [MirrorPolicy]. First-use (`null`/empty) returns the
  /// default policy; corrupt JSON or read exceptions fail closed (disabled +
  /// icon-only) so background delivery cannot bypass privacy settings.
  @override
  Future<MirrorPolicy> loadPolicy() => _withPersistenceLock(() async {
    if (_isPermanentlyFailedClosed) {
      return const MirrorPolicy(
        notificationsEnabled: false,
        widgetsEnabled: false,
        privacyFilter: MirrorPrivacyFilter.icon,
      );
    }
    final wasInitialized = _engine is _EngineRustReady;
    if (await _ensureRustReady()) {
      if (wasInitialized) {
        try {
          await _refreshRustSnapshot();
        } catch (_) {
          return const MirrorPolicy(
            notificationsEnabled: false,
            widgetsEnabled: false,
            privacyFilter: MirrorPrivacyFilter.icon,
          );
        }
      }
      return _cachedPolicy;
    }
    if (isFailedClosed) {
      return const MirrorPolicy(
        notificationsEnabled: false,
        widgetsEnabled: false,
        privacyFilter: MirrorPrivacyFilter.icon,
      );
    }
    try {
      final raw = await _persistence.loadPolicyJson();
      if (raw == null || raw.isEmpty) return const MirrorPolicy();
      final decoded = jsonDecode(raw);
      if (decoded is Map<String, Object?>) {
        return MirrorPolicy.fromJson(decoded);
      }
      return const MirrorPolicy(
        notificationsEnabled: false,
        widgetsEnabled: false,
        privacyFilter: MirrorPrivacyFilter.icon,
      );
    } catch (_) {
      return const MirrorPolicy(
        notificationsEnabled: false,
        widgetsEnabled: false,
        privacyFilter: MirrorPrivacyFilter.icon,
      );
    }
  });

  @override
  Future<void> savePolicy(
    MirrorPolicy policy, {
    int? expectedPolicyGeneration,
  }) {
    // Capture the expected base generation at call time (BEFORE entering the
    // persistence queue) and prefer the policy snapshot's own immutable
    // generation so a subsequent load()/refresh cannot silently authorize a
    // stale policy object (`OD-145` #1a).
    final capturedExpGen =
        expectedPolicyGeneration ??
        (policy.generation > 0
            ? policy.generation
            : (_policyGeneration > 0 ? _policyGeneration : null));
    return _withPersistenceLock(() async {
      if (_isPermanentlyFailedClosed) return;
      if (await _ensureRustReady()) {
        await _runRustOp({
          'op': 'setPolicy',
          'notifications_enabled': policy.notificationsEnabled,
          'widgets_enabled': policy.widgetsEnabled,
          'privacy_filter': policy.privacyFilter.name,
          'expected_policy_generation': ?capturedExpGen,
        });
        return;
      }
      if (!_allowsLegacyFallback) return;
      _cachedPolicy = policy;
      await _persistence.savePolicyJson(jsonEncode(policy.toJson()));
    });
  }

  Future<void> saveBoard(
    String boardId,
    Map<String, Object?> boardJson, {
    int? expectedBoardGeneration,
  }) => _withPersistenceLock(() async {
    if (_isPermanentlyFailedClosed) return;
    if (await _ensureRustReady()) {
      await _runRustOp({
        'op': 'saveBoard',
        'board_id': boardId,
        'board_json': boardJson,
        'expected_board_generation': ?expectedBoardGeneration,
      });
    }
  });

  Future<void> removeBoard(
    String boardId, {
    int? expectedBoardGeneration,
  }) => _withPersistenceLock(() async {
    if (_isPermanentlyFailedClosed) return;
    if (await _ensureRustReady()) {
      await _runRustOp({
        'op': 'removeBoard',
        'board_id': boardId,
        'expected_board_generation': ?expectedBoardGeneration,
      });
    }
  });

  Future<void> updateBoardMetadata(
    String boardId,
    List<String> notificationPackages, {
    int? expectedBoardGeneration,
  }) => _withPersistenceLock(() async {
    if (_isPermanentlyFailedClosed) return;
    if (await _ensureRustReady()) {
      await _runRustOp({
        'op': 'updateBoardMetadata',
        'board_id': boardId,
        'notification_packages': notificationPackages,
        'expected_board_generation': ?expectedBoardGeneration,
      });
    }
  });

  Future<void> recordPackageEvent(String packageName) =>
      _withPersistenceLock(() async {
        if (_isPermanentlyFailedClosed) return;
        if (await _ensureRustReady()) {
          await _runRustOp({
            'op': 'recordPackageEvent',
            'package_name': packageName,
          });
        }
      });

  /// Atomically imports any unacknowledged native demand inbox entries into
  /// Rust's single-writer store, and ONLY acknowledges the native inbox AFTER
  /// Rust commits (`OD-146`). Idempotent across duplicate readers or crash
  /// between Rust commit and native ack.
  Future<int> importNativeDemandInbox() => _withPersistenceLock(() async {
    if (_isPermanentlyFailedClosed) return 0;
    if (!await _ensureRustReady()) return 0;
    final inbox = await _persistence.readDemandInbox();
    if (_disposed || inbox == null || inbox.isEmpty) return 0;
    final res = await _runRustOp({
      'op': 'importDemandInbox',
      'epoch': inbox.epoch,
      'rescan_required': inbox.rescanRequired,
      'rescan_event_number': inbox.rescanEventNumber,
      'entries': [for (final e in inbox.entries) e.toRustEntryJson()],
    });
    if (_disposed || res == null) return 0;
    await _persistence.ackDemandInbox(
      epoch: inbox.epoch,
      ackedEntries: {
        for (final e in inbox.entries) e.packageName: e.eventNumber,
      },
      ackedRescanEventNumber: inbox.rescanRequired
          ? inbox.rescanEventNumber
          : 0,
    );
    return inbox.entries.length + (inbox.rescanRequired ? 1 : 0);
  });

  /// Requests native OS schedule reconciliation from the latest committed
  /// `mirror_state_v1.json` and any unimported native demand inbox entries.
  Future<void> reconcileSchedule() async {
    if (_disposed || _isPermanentlyFailedClosed) return;
    await _persistence.reconcileMirrorSchedule(_stateGeneration);
  }

  @override
  Future<MirrorClaimOutcome> claimAttempt(
    String ruleId,
    String targetKey, {
    int? claimTtlMs,
    bool force = false,
    int? expectedCheckpointVersion,
  }) async {
    if (!usesRustEngine || !RustLib.instance.initialized) {
      return const MirrorClaimOutcome();
    }
    try {
      final res = await _runRustOp({
        'op': 'claimAttempt',
        'rule_id': ruleId,
        'target_key': targetKey,
        'claim_ttl_ms': ?claimTtlMs,
        'force': force,
        'expected_checkpoint_version': ?expectedCheckpointVersion,
      });
      final claimJson = res?['claim'];
      final deferredUntil = (res?['deferredUntilMs'] as num?)?.toInt();
      final reason = res?['rejectionReason'] as String?;
      return MirrorClaimOutcome(
        claim: claimJson is Map<String, Object?>
            ? MirrorAttemptClaim.fromJson(claimJson)
            : null,
        deferredUntilMs: deferredUntil,
        rejectionReason: reason,
      );
    } catch (err) {
      return MirrorClaimOutcome(rejectionReason: err.toString());
    }
  }

  @override
  Future<bool> validateClaim(int attemptId) async {
    if (!usesRustEngine || !RustLib.instance.initialized) return true;
    try {
      await _runRustOp({'op': 'validateClaim', 'attempt_id': attemptId});
      return true;
    } catch (_) {
      return false;
    }
  }

  @override
  Future<bool> completeClaimSent(
    int attemptId, {
    String? contentKey,
    bool usedFullRefresh = true,
  }) async {
    if (!usesRustEngine || !RustLib.instance.initialized) return false;
    try {
      await _runRustOp({
        'op': 'completeClaimSent',
        'attempt_id': attemptId,
        'content_key': ?contentKey,
        'used_full_refresh': usedFullRefresh,
      });
      return true;
    } catch (_) {
      return false;
    }
  }

  @override
  Future<bool> completeClaimUnchanged(int attemptId) async {
    if (!usesRustEngine || !RustLib.instance.initialized) return false;
    try {
      await _runRustOp({
        'op': 'completeClaimUnchanged',
        'attempt_id': attemptId,
      });
      return true;
    } catch (_) {
      return false;
    }
  }

  @override
  Future<void> completeClaimFailed(int attemptId) async {
    if (!usesRustEngine || !RustLib.instance.initialized) return;
    try {
      await _runRustOp({'op': 'completeClaimFailed', 'attempt_id': attemptId});
    } catch (_) {}
  }

  @override
  Future<void> completeClaimDeferred(
    int attemptId, {
    int retryDelayMs = 5000,
  }) async {
    if (!usesRustEngine || !RustLib.instance.initialized) return;
    try {
      await _runRustOp({
        'op': 'completeClaimDeferred',
        'attempt_id': attemptId,
        'retry_delay_ms': retryDelayMs,
      });
    } catch (_) {}
  }

  @override
  Future<void> releaseClaim(int attemptId) async {
    if (!usesRustEngine || !RustLib.instance.initialized) return;
    try {
      await _runRustOp({'op': 'releaseClaim', 'attempt_id': attemptId});
    } catch (_) {}
  }

  Future<void> _persist() async {
    final encoded = jsonEncode(
      _rules.values.map((r) => r.toJson()).toList(growable: false),
    );
    await _persistence.saveJson(encoded);
  }

  Future<void> _mutate(
    void Function() fn, {
    Map<String, Object?>? nativeOp,
    Map<String, Object?>? rustOp,
  }) => _withPersistenceLock(() async {
    if (_isPermanentlyFailedClosed) return;
    if (rustOp != null && await _ensureRustReady()) {
      await _runRustOp(rustOp);
      return;
    }
    // Only an explicitly unsupported platform may mutate legacy JSON state.
    if (!_allowsLegacyFallback) return;
    if (nativeOp != null) {
      final nativeResult = await _persistence.mutateNative(nativeOp);
      if (nativeResult != null) {
        if (_disposed) return;
        _applyRulesJson(nativeResult);
        _loaded = true;
        _safeNotify();
        return;
      }
    }
    if (_loaded) {
      await _reloadIntoMap();
      if (_disposed) return;
    }
    fn();
    _safeNotify();
    await _persist();
  });

  /// Merges configuration fields from [rule] into any existing rule while
  /// preserving live runtime delivery checkpoints (`lastSentByTargetMs`,
  /// `lastContentKeyByTarget`, `partialCountByTarget`, failure backoffs,
  /// `pendingTargets`) and preserving a newer `enabled` state when editing
  /// from an older revision.
  @override
  Future<void> upsert(MirrorRule rule) => _mutate(
    () {
      final prev = _rules[rule.id];
      final normalizedMax = (rule.maxIntervalSeconds != null &&
              rule.maxIntervalSeconds! < rule.minIntervalSeconds)
          ? rule.minIntervalSeconds
          : rule.maxIntervalSeconds;
      if (prev == null) {
        _rules[rule.id] = rule.copyWith(
          maxIntervalSeconds: normalizedMax,
          clearMaxInterval: normalizedMax == null,
          revision: rule.revision + 1,
        );
        return;
      }
      final validTargets = rule.targetDeviceKeys.toSet();
      Map<String, T> keepValid<T>(Map<String, T> m) => {
        for (final e in m.entries)
          if (validTargets.contains(e.key)) e.key: e.value,
      };
      final staleEdit = rule.revision < prev.revision;
      _rules[rule.id] = prev.copyWith(
        label: rule.label,
        targetDeviceKeys: rule.targetDeviceKeys,
        enabled: staleEdit ? prev.enabled : rule.enabled,
        minIntervalSeconds: rule.minIntervalSeconds,
        maxIntervalSeconds: normalizedMax,
        clearMaxInterval: normalizedMax == null,
        watchRegion: rule.watchRegion,
        clearWatchRegion: rule.watchRegion == null,
        privacyFilter: rule.privacyFilter,
        autoContrast: rule.autoContrast,
        algorithm: rule.algorithm,
        refreshMode: rule.refreshMode,
        fullRefreshEvery: rule.fullRefreshEvery,
        onlyOnUpdate: rule.onlyOnUpdate,
        lastSentByTargetMs: keepValid(prev.lastSentByTargetMs),
        lastContentKeyByTarget: keepValid(prev.lastContentKeyByTarget),
        partialCountByTarget: keepValid(prev.partialCountByTarget),
        lastFailedByTargetMs: keepValid(prev.lastFailedByTargetMs),
        failureCountByTarget: keepValid(prev.failureCountByTarget),
        pendingTargets: prev.pendingTargets.where(validTargets.contains).toSet(),
        revision: prev.revision + 1,
      );
    },
    nativeOp: {
      'op': 'upsert',
      'id': rule.id,
      'ruleJson': jsonEncode(rule.toJson()),
    },
    rustOp: {
      'op': 'upsertRule',
      'rule': {
        'id': rule.id,
        'kind': rule.kind.name,
        'sourceId': rule.sourceId,
        'label': rule.label,
        'targetDeviceKeys': rule.targetDeviceKeys,
        'enabled': rule.enabled,
        'minIntervalSeconds': rule.minIntervalSeconds,
        'maxIntervalSeconds': rule.maxIntervalSeconds,
        'watchRegion': rule.watchRegion?.toJson(),
        'privacyFilter': rule.privacyFilter.name,
        'autoContrast': rule.autoContrast,
        'algorithm': rule.algorithm,
        'refreshMode': rule.refreshMode,
        'fullRefreshEvery': rule.fullRefreshEvery,
        'onlyOnUpdate': rule.onlyOnUpdate,
        'baseRevision': rule.revision > 0 ? rule.revision : null,
      },
    },
  );

  @override
  Future<void> remove(String id, {int? expectedRevision}) => _mutate(
    () {
      _rules.remove(id);
    },
    nativeOp: {'op': 'remove', 'id': id},
    rustOp: {
      'op': 'removeRule',
      'id': id,
      'expected_revision': ?(expectedRevision ?? _rules[id]?.revision),
    },
  );

  @override
  Future<void> setEnabled(
    String id,
    bool enabled, {
    int? expectedRevision,
  }) => _mutate(
    () {
      final existing = _rules[id];
      if (existing == null) return;
      _rules[id] = existing.copyWith(
        enabled: enabled,
        revision: existing.revision + 1,
      );
    },
    nativeOp: {'op': 'setEnabled', 'id': id, 'enabled': enabled},
    rustOp: {
      'op': 'setRuleEnabled',
      'id': id,
      'enabled': enabled,
      'expected_revision': ?(expectedRevision ?? _rules[id]?.revision),
    },
  );

  /// Records a completed send against the latest persisted state without
  /// resurrecting a removed rule, re-enabling a disabled rule, overwriting
  /// a newer configuration revision, or overwriting a newer send timestamp.
  Future<void> recordSent(
    String id,
    String targetKey,
    int nowMs, {
    String? contentKey,
    bool usedFullRefresh = true,
    int? expectedRevision,
    int? expectedSourceSeq,
  }) => _mutate(
    () {
      final existing = _rules[id];
      if (existing == null || !existing.targetDeviceKeys.contains(targetKey)) {
        return;
      }
      if (expectedRevision != null && existing.revision != expectedRevision) {
        return;
      }
      final prevTs = existing.lastSentByTargetMs[targetKey];
      if (prevTs != null && prevTs >= nowMs) {
        return;
      }
      final nextMap = Map<String, int>.of(existing.lastSentByTargetMs)
        ..[targetKey] = nowMs;
      final nextContent = Map<String, String>.of(existing.lastContentKeyByTarget);
      if (contentKey != null && contentKey.isNotEmpty) {
        nextContent[targetKey] = contentKey;
      }
      final nextPartial = Map<String, int>.of(existing.partialCountByTarget);
      if (usedFullRefresh) {
        nextPartial[targetKey] = 0;
      } else {
        nextPartial[targetKey] = (nextPartial[targetKey] ?? 0) + 1;
      }
      final nextFailed = Map<String, int>.of(existing.lastFailedByTargetMs)
        ..remove(targetKey);
      final nextFailCount = Map<String, int>.of(existing.failureCountByTarget)
        ..remove(targetKey);
      final nextPending = Set<String>.of(existing.pendingTargets);
      final demandAdvanced =
          expectedSourceSeq != null &&
          (_localDemandSeq[id] ?? 0) != expectedSourceSeq;
      if (!demandAdvanced) {
        nextPending.remove(targetKey);
      }
      _rules[id] = existing.copyWith(
        lastSentByTargetMs: nextMap,
        lastContentKeyByTarget: nextContent,
        partialCountByTarget: nextPartial,
        lastFailedByTargetMs: nextFailed,
        failureCountByTarget: nextFailCount,
        pendingTargets: nextPending,
      );
    },
    nativeOp: {
      'op': 'recordSent',
      'id': id,
      'targetKey': targetKey,
      'nowMs': nowMs,
      'contentKey': ?contentKey,
      'usedFullRefresh': usedFullRefresh,
      'expectedRevision': ?expectedRevision,
    },
    rustOp: {
      'op': 'recordSentDirect',
      'id': id,
      'target_key': targetKey,
      'content_key': ?contentKey,
      'used_full_refresh': usedFullRefresh,
      'expected_revision': ?expectedRevision,
    },
  );

  /// Records a failed upload for [targetKey] so out-of-range devices back off
  /// (`2m -> 5m -> 15m`) instead of hammering BLE connects on every trigger.
  Future<void> recordFailed(
    String id,
    String targetKey,
    int nowMs, {
    int? expectedRevision,
  }) => _mutate(
    () {
      final existing = _rules[id];
      if (existing == null || !existing.targetDeviceKeys.contains(targetKey)) {
        return;
      }
      if (expectedRevision != null && existing.revision != expectedRevision) {
        return;
      }
      final nextFailed = Map<String, int>.of(existing.lastFailedByTargetMs)
        ..[targetKey] = nowMs;
      final nextFailCount = Map<String, int>.of(existing.failureCountByTarget)
        ..[targetKey] = ((existing.failureCountByTarget[targetKey] ?? 0) + 1)
            .clamp(1, 10);
      _rules[id] = existing.copyWith(
        lastFailedByTargetMs: nextFailed,
        failureCountByTarget: nextFailCount,
      );
    },
    nativeOp: {
      'op': 'recordFailed',
      'id': id,
      'targetKey': targetKey,
      'nowMs': nowMs,
      'expectedRevision': ?expectedRevision,
    },
    rustOp: {
      'op': 'recordFailedDirect',
      'id': id,
      'target_key': targetKey,
      'expected_revision': ?expectedRevision,
    },
  );

  /// Marks [targetKeys] as having queued updates waiting for cooldown expiry.
  Future<void> markPending(String id, Iterable<String> targetKeys) => _mutate(
    () {
      final existing = _rules[id];
      if (existing == null || !existing.enabled) return;
      final valid = targetKeys
          .where(existing.targetDeviceKeys.contains)
          .toList(growable: false);
      if (valid.isEmpty) return;
      _localDemandSeq[id] = (_localDemandSeq[id] ?? 0) + 1;
      final nextPending = Set<String>.of(existing.pendingTargets)..addAll(valid);
      if (nextPending.length == existing.pendingTargets.length) return;
      _rules[id] = existing.copyWith(pendingTargets: nextPending);
    },
    nativeOp: {
      'op': 'markPending',
      'id': id,
      'targetKeys': targetKeys.toList(growable: false),
    },
    rustOp: {
      'op': 'markPending',
      'id': id,
      'target_keys': targetKeys.toList(growable: false),
    },
  );

  /// Removes [targetKey] from pendingTargets (e.g., when skipped as unchanged).
  Future<void> clearPending(
    String id,
    String targetKey, {
    int? expectedRevision,
    int? expectedSourceSeq,
  }) => _mutate(
    () {
      final existing = _rules[id];
      if (existing == null || !existing.pendingTargets.contains(targetKey)) {
        return;
      }
      if (expectedRevision != null && existing.revision != expectedRevision) {
        return;
      }
      if (expectedSourceSeq != null &&
          (_localDemandSeq[id] ?? 0) != expectedSourceSeq) {
        return;
      }
      final nextPending = Set<String>.of(existing.pendingTargets)
        ..remove(targetKey);
      _rules[id] = existing.copyWith(pendingTargets: nextPending);
    },
    nativeOp: {
      'op': 'clearPending',
      'id': id,
      'targetKey': targetKey,
      'expectedRevision': ?expectedRevision,
    },
    rustOp: {
      'op': 'clearPending',
      'id': id,
      'target_key': targetKey,
      'expected_revision': ?expectedRevision,
      'expected_source_seq': ?expectedSourceSeq,
    },
  );

  @override
  void dispose() {
    _disposed = true;
    super.dispose();
  }
}
