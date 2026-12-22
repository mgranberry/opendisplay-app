import 'mirror_rules.dart';

/// Pure legacy JSON mutation helpers used ONLY on platforms where the durable
/// Rust mirror store explicitly reports [MirrorBootstrapStatus.unsupported]
/// (`OD-161` item 4).
///
/// Android and any platform with a configured durable store path must never
/// execute these fallback mutations.
final class LegacyMirrorJsonAdapter {
  const LegacyMirrorJsonAdapter._();

  static void applyUpsert(Map<String, MirrorRule> rules, MirrorRule rule) {
    final prev = rules[rule.id];
    final normalizedMax = (rule.maxIntervalSeconds != null &&
            rule.maxIntervalSeconds! < rule.minIntervalSeconds)
        ? rule.minIntervalSeconds
        : rule.maxIntervalSeconds;
    if (prev == null) {
      rules[rule.id] = rule.copyWith(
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
    rules[rule.id] = prev.copyWith(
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
  }

  static void applySetEnabled(
    Map<String, MirrorRule> rules,
    String id,
    bool enabled,
  ) {
    final existing = rules[id];
    if (existing == null) return;
    rules[id] = existing.copyWith(
      enabled: enabled,
      revision: existing.revision + 1,
    );
  }

  static void applyRecordSent(
    Map<String, MirrorRule> rules,
    Map<String, int> localDemandSeq, {
    required String id,
    required String targetKey,
    required int nowMs,
    String? contentKey,
    bool usedFullRefresh = true,
    int? expectedRevision,
    int? expectedSourceSeq,
  }) {
    final existing = rules[id];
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
        (localDemandSeq[id] ?? 0) != expectedSourceSeq;
    if (!demandAdvanced) {
      nextPending.remove(targetKey);
    }
    rules[id] = existing.copyWith(
      lastSentByTargetMs: nextMap,
      lastContentKeyByTarget: nextContent,
      partialCountByTarget: nextPartial,
      lastFailedByTargetMs: nextFailed,
      failureCountByTarget: nextFailCount,
      pendingTargets: nextPending,
    );
  }

  static void applyRecordFailed(
    Map<String, MirrorRule> rules, {
    required String id,
    required String targetKey,
    required int nowMs,
    int? expectedRevision,
  }) {
    final existing = rules[id];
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
    rules[id] = existing.copyWith(
      lastFailedByTargetMs: nextFailed,
      failureCountByTarget: nextFailCount,
    );
  }

  static void applyMarkPending(
    Map<String, MirrorRule> rules,
    Map<String, int> localDemandSeq, {
    required String id,
    required Iterable<String> targetKeys,
  }) {
    final existing = rules[id];
    if (existing == null || !existing.enabled) return;
    final valid = targetKeys
        .where(existing.targetDeviceKeys.contains)
        .toList(growable: false);
    if (valid.isEmpty) return;
    localDemandSeq[id] = (localDemandSeq[id] ?? 0) + 1;
    final nextPending = Set<String>.of(existing.pendingTargets)..addAll(valid);
    if (nextPending.length == existing.pendingTargets.length) return;
    rules[id] = existing.copyWith(pendingTargets: nextPending);
  }

  static void applyClearPending(
    Map<String, MirrorRule> rules,
    Map<String, int> localDemandSeq, {
    required String id,
    required String targetKey,
    int? expectedRevision,
    int? expectedSourceSeq,
  }) {
    final existing = rules[id];
    if (existing == null || !existing.pendingTargets.contains(targetKey)) {
      return;
    }
    if (expectedRevision != null && existing.revision != expectedRevision) {
      return;
    }
    if (expectedSourceSeq != null &&
        (localDemandSeq[id] ?? 0) != expectedSourceSeq) {
      return;
    }
    final nextPending = Set<String>.of(existing.pendingTargets)
      ..remove(targetKey);
    rules[id] = existing.copyWith(pendingTargets: nextPending);
  }
}
