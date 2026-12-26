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

