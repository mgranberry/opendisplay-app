import 'dart:async';
import 'dart:convert';
import 'dart:ui' as ui;

import 'package:flutter/foundation.dart';
import 'package:flutter/services.dart';

import '../mock/studio_mocks.dart';

/// Persisted global mirroring policy shared between foreground UI and headless
/// background runs (`OD-131` / `OD-132`).
@immutable
class MirrorPolicy {
  const MirrorPolicy({
    this.notificationsEnabled = true,
    this.widgetsEnabled = true,
    this.privacyFilter = MirrorPrivacyFilter.full,
  });

  final bool notificationsEnabled;
  final bool widgetsEnabled;
  final MirrorPrivacyFilter privacyFilter;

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

/// Computes an exact FNV-1a 32-bit digest over raw decoded RGBA pixel bytes
/// plus render-context metadata ([tag]).
///
/// When [watchRegion] is provided, hashes only the RGBA pixels inside that
/// normalized rectangle so scrolling elements outside the region (such as
/// Dexcom G7's 30 s 1-px chart drift) do not trigger redundant refreshes.
///
/// Unlike compressed PNG hashing, this ignores zlib/metadata differences and
/// `sbn.postTime` bumps. Unlike a coarse `48×30` thumbnail, this catches
/// single-digit BG changes (`8 -> 9`), arrow rotations, and thin graph ticks.
Future<String> mirrorVisualSignature(
  Uint8List pngBytes, {
  String tag = '',
  WatchRegion? watchRegion,
}) async {
  ui.Codec? codec;
  ui.Image? image;
  try {
    codec = await ui.instantiateImageCodec(pngBytes);
    final frame = await codec.getNextFrame();
    image = frame.image;
    final data = await image.toByteData(format: ui.ImageByteFormat.rawRgba);
    if (data == null) return '${mirrorContentHash(pngBytes)}:$tag';
    final rgba = data.buffer.asUint8List();
    if (watchRegion == null) {
      return 'rgba:${image.width}x${image.height}:${mirrorContentHash(rgba)}:$tag';
    }
    final r = watchRegion.normalized();
    final w = image.width;
    final h = image.height;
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
    return 'rgba:${w}x$h:wr(${r.tag}):$digest:$tag';
  } catch (_) {
    return '${mirrorContentHash(pngBytes)}:$tag';
  } finally {
    image?.dispose();
    codec?.dispose();
  }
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
    this.revision = 0,
  }) : targetDeviceKeys = List.unmodifiable(
         targetDeviceKeys.where((k) => k.isNotEmpty).toSet(),
       ),
       lastSentByTargetMs = Map.unmodifiable(lastSentByTargetMs),
       lastContentKeyByTarget = Map.unmodifiable(lastContentKeyByTarget),
       partialCountByTarget = Map.unmodifiable(partialCountByTarget),
       lastFailedByTargetMs = Map.unmodifiable(lastFailedByTargetMs),
       failureCountByTarget = Map.unmodifiable(failureCountByTarget),
       pendingTargets = Set.unmodifiable(pendingTargets);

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

  /// Returns true when [maxIntervalSeconds] is configured and [targetKey] has
  /// gone at least that long since its last send.
  bool isHeartbeatDue(String targetKey, int nowMs) {
    final maxSec = maxIntervalSeconds;
    if (maxSec == null || maxSec < 30) return false;
    final last = lastSentByTargetMs[targetKey];
    if (last == null) return false;
    return nowMs - last >= maxSec.clamp(30, 86400) * 1000;
  }

  /// Remaining milliseconds until the next heartbeat for [targetKey], or `null`
  /// if heartbeat is disabled or [targetKey] has never been sent.
  int? remainingHeartbeatMs(String targetKey, int nowMs) {
    final maxSec = maxIntervalSeconds;
    if (maxSec == null || maxSec < 30) return null;
    final last = lastSentByTargetMs[targetKey];
    if (last == null) return null;
    final maxMs = maxSec.clamp(30, 86400) * 1000;
    final rem = maxMs - (nowMs - last);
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

  /// Returns all configured target keys whose debounce interval and failure
  /// backoff have elapsed at [nowMs].
  List<String> dueTargets(int nowMs) {
    if (!enabled || targetDeviceKeys.isEmpty) return const [];
    final minMs = minIntervalSeconds.clamp(10, 86400) * 1000;
    return targetDeviceKeys
        .where((key) {
          if (remainingBackoffMs(key, nowMs) > 0) return false;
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
      revision: (json['revision'] as num?)?.toInt() ?? 0,
    );
  }
}

/// Persistence adapter for [MirrorRuleStore].
abstract class MirrorRulePersistence {
  Future<String?> loadJson();
  Future<void> saveJson(String json);
  Future<String?> loadPolicyJson() async => null;
  Future<void> savePolicyJson(String json) async {}
}

class MethodChannelMirrorRulePersistence implements MirrorRulePersistence {
  MethodChannelMirrorRulePersistence({MethodChannel? channel})
    : _channel =
          channel ?? const MethodChannel('org.opendisplay.studio/device_store');

  final MethodChannel _channel;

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
}

/// Stores and debounces persistent multi-target notification and AppWidget
/// auto-mirror rules.
class MirrorRuleStore extends ChangeNotifier {
  MirrorRuleStore({MirrorRulePersistence? persistence})
    : _persistence = persistence ?? MethodChannelMirrorRulePersistence();

  final MirrorRulePersistence _persistence;
  final Map<String, MirrorRule> _rules = {};
  bool _loaded = false;
  bool _disposed = false;

  bool get isLoaded => _loaded;
  List<MirrorRule> get rules => _rules.values.toList(growable: false);

  MirrorRule? ruleForId(String id) => _rules[id];

  MirrorRule? ruleForNotification(String packageName) =>
      _rules[MirrorRule.notificationId(packageName)];

  MirrorRule? ruleForWidget(int appWidgetId) =>
      _rules[MirrorRule.widgetId(appWidgetId)];

  void _safeNotify() {
    if (!_disposed) {
      notifyListeners();
    }
  }

  Future<void> _reloadIntoMap() async {
    final raw = await _persistence.loadJson();
    if (_disposed) return;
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

  Future<void> load() => _withPersistenceLock(() async {
    await _reloadIntoMap();
    if (_disposed) return;
    _loaded = true;
    _safeNotify();
  });

  Future<MirrorPolicy> loadPolicy() async {
    final raw = await _persistence.loadPolicyJson();
    if (raw == null || raw.isEmpty) return const MirrorPolicy();
    try {
      final decoded = jsonDecode(raw);
      if (decoded is Map<String, Object?>) {
        return MirrorPolicy.fromJson(decoded);
      }
    } catch (_) {}
    return const MirrorPolicy();
  }

  Future<void> savePolicy(MirrorPolicy policy) async {
    await _persistence.savePolicyJson(jsonEncode(policy.toJson()));
  }

  Future<void> _persist() async {
    final encoded = jsonEncode(
      _rules.values.map((r) => r.toJson()).toList(growable: false),
    );
    await _persistence.saveJson(encoded);
  }

  Future<void> _mutate(void Function() fn) => _withPersistenceLock(() async {
    if (_loaded) {
      await _reloadIntoMap();
      if (_disposed) return;
    }
    fn();
    _safeNotify();
    await _persist();
  });

  Future<void> upsert(MirrorRule rule) => _mutate(() {
    final prev = _rules[rule.id];
    final nextRev = (prev != null ? prev.revision : rule.revision) + 1;
    _rules[rule.id] = rule.copyWith(revision: nextRev);
  });

  Future<void> remove(String id) => _mutate(() {
    _rules.remove(id);
  });

  Future<void> setEnabled(String id, bool enabled) => _mutate(() {
    final existing = _rules[id];
    if (existing == null) return;
    _rules[id] = existing.copyWith(
      enabled: enabled,
      revision: existing.revision + 1,
    );
  });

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
  }) => _mutate(() {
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
    final nextPending = Set<String>.of(existing.pendingTargets)
      ..remove(targetKey);
    _rules[id] = existing.copyWith(
      lastSentByTargetMs: nextMap,
      lastContentKeyByTarget: nextContent,
      partialCountByTarget: nextPartial,
      lastFailedByTargetMs: nextFailed,
      failureCountByTarget: nextFailCount,
      pendingTargets: nextPending,
    );
  });

  /// Records a failed upload for [targetKey] so out-of-range devices back off
  /// (`2m -> 5m -> 15m`) instead of hammering BLE connects on every trigger.
  Future<void> recordFailed(
    String id,
    String targetKey,
    int nowMs, {
    int? expectedRevision,
  }) => _mutate(() {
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
  });

  /// Marks [targetKeys] as having queued updates waiting for cooldown expiry.
  Future<void> markPending(String id, Iterable<String> targetKeys) => _mutate(
    () {
      final existing = _rules[id];
      if (existing == null || !existing.enabled) return;
      final nextPending = Set<String>.of(existing.pendingTargets)
        ..addAll(targetKeys.where(existing.targetDeviceKeys.contains));
      if (nextPending.length == existing.pendingTargets.length) return;
      _rules[id] = existing.copyWith(pendingTargets: nextPending);
    },
  );

  /// Removes [targetKey] from pendingTargets (e.g., when skipped as unchanged).
  Future<void> clearPending(
    String id,
    String targetKey, {
    int? expectedRevision,
  }) => _mutate(() {
    final existing = _rules[id];
    if (existing == null || !existing.pendingTargets.contains(targetKey)) {
      return;
    }
    if (expectedRevision != null && existing.revision != expectedRevision) {
      return;
    }
    final nextPending = Set<String>.of(existing.pendingTargets)
      ..remove(targetKey);
    _rules[id] = existing.copyWith(pendingTargets: nextPending);
  });

  @override
  void dispose() {
    _disposed = true;
    super.dispose();
  }
}
