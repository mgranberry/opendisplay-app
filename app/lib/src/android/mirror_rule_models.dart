part of 'mirror_rules.dart';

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
  /// once this interval elapses even if the watched region did not change.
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

  static Map<String, int> _parseIntMap(
    Object? raw, {
    int? minVal,
    int? maxVal,
  }) {
    final out = <String, int>{};
    if (raw is! Map<String, Object?>) return out;
    for (final entry in raw.entries) {
      if (entry.value is num) {
        var v = (entry.value as num).toInt();
        if (minVal != null && maxVal != null) {
          v = v.clamp(minVal, maxVal);
        }
        out[entry.key] = v;
      }
    }
    return out;
  }

  static Map<String, String> _parseStringMap(Object? raw) {
    final out = <String, String>{};
    if (raw is! Map<String, Object?>) return out;
    for (final entry in raw.entries) {
      if (entry.value is String) {
        out[entry.key] = entry.value as String;
      }
    }
    return out;
  }

  factory MirrorRule.fromJson(Map<String, Object?> json) {
    final kindStr = json['kind'] as String? ?? 'notification';
    final privacyStr = json['privacyFilter'] as String? ?? 'full';

    final targets = <String>[];
    final rawList = json['targetDeviceKeys'];
    if (rawList is List<Object?>) {
      for (final entry in rawList) {
        if (entry is String && entry.isNotEmpty) targets.add(entry);
      }
    } else if (json['targetDeviceKey'] is String) {
      // Backwards-compatible migration from single-target JSON.
      final single = json['targetDeviceKey'] as String;
      if (single.isNotEmpty) targets.add(single);
    }

    final sentMap = _parseIntMap(json['lastSentByTargetMs']);
    if (sentMap.isEmpty && json['lastSentAtMs'] is num && targets.isNotEmpty) {
      sentMap[targets.first] = (json['lastSentAtMs'] as num).toInt();
    }

    final pending = <String>{};
    final rawPending = json['pendingTargets'];
    if (rawPending is List<Object?>) {
      for (final entry in rawPending) {
        if (entry is String && entry.isNotEmpty) pending.add(entry);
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
      lastContentKeyByTarget: _parseStringMap(json['lastContentKeyByTarget']),
      partialCountByTarget: _parseIntMap(
        json['partialCountByTarget'],
        minVal: 0,
        maxVal: 10000,
      ),
      lastFailedByTargetMs: _parseIntMap(json['lastFailedByTargetMs']),
      failureCountByTarget: _parseIntMap(
        json['failureCountByTarget'],
        minVal: 0,
        maxVal: 100,
      ),
      pendingTargets: pending,
      retryAfterByTargetMs: _parseIntMap(json['retryAfterByTargetMs']),
      heartbeatResolvedAtByTargetMs: _parseIntMap(
        json['heartbeatResolvedAtByTargetMs'],
      ),
      checkpointVersionByTarget: _parseIntMap(
        json['checkpointVersionByTarget'],
      ),
      revision: (json['revision'] as num?)?.toInt() ?? 0,
    );
  }
}
