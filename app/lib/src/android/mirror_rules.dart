import 'dart:convert';
import 'dart:ui' as ui;

import 'package:flutter/foundation.dart';
import 'package:flutter/services.dart';

import '../mock/studio_mocks.dart';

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

/// Computes an exact FNV-1a 32-bit digest over raw decoded RGBA pixel bytes
/// plus render-context metadata ([tag]).
///
/// Unlike compressed PNG hashing, this ignores zlib/metadata differences and
/// `sbn.postTime` bumps. Unlike a coarse `48×30` thumbnail, this catches
/// single-digit BG changes (`8 -> 9`), arrow rotations, and thin graph ticks.
Future<String> mirrorVisualSignature(
  Uint8List pngBytes, {
  String tag = '',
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
    return 'rgba:${image.width}x${image.height}:${mirrorContentHash(rgba)}:$tag';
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
    this.privacyFilter = MirrorPrivacyFilter.full,
    this.autoContrast = false,
    this.algorithm = 'floyd_steinberg',
    this.refreshMode = 'full',
    this.onlyOnUpdate = true,
    Map<String, int> lastSentByTargetMs = const {},
    Map<String, String> lastContentKeyByTarget = const {},
    Set<String> pendingTargets = const {},
  }) : targetDeviceKeys = List.unmodifiable(
         targetDeviceKeys.where((k) => k.isNotEmpty).toSet(),
       ),
       lastSentByTargetMs = Map.unmodifiable(lastSentByTargetMs),
       lastContentKeyByTarget = Map.unmodifiable(lastContentKeyByTarget),
       pendingTargets = Set.unmodifiable(pendingTargets);

  final String id;
  final MirrorRuleKind kind;
  final String sourceId;
  final String label;
  final List<String> targetDeviceKeys;
  final bool enabled;
  final int minIntervalSeconds;
  final MirrorPrivacyFilter privacyFilter;
  final bool autoContrast;
  final String algorithm;
  /// Preferred EPD refresh style (`full`, `fast`, `partial`, etc.).
  final String refreshMode;
  /// When true, only pushes when source content/timestamp has changed since
  /// the last push to that target (avoids redundant e-paper flashes).
  final bool onlyOnUpdate;
  final Map<String, int> lastSentByTargetMs;
  final Map<String, String> lastContentKeyByTarget;
  /// Targets that received a push update during cooldown and should send the
  /// latest data as soon as [minIntervalSeconds] elapses.
  final Set<String> pendingTargets;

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
    MirrorPrivacyFilter? privacyFilter,
    bool? autoContrast,
    String? algorithm,
    String? refreshMode,
    bool? onlyOnUpdate,
    Map<String, int>? lastSentByTargetMs,
    Map<String, String>? lastContentKeyByTarget,
    Set<String>? pendingTargets,
  }) {
    return MirrorRule(
      id: id,
      kind: kind,
      sourceId: sourceId,
      label: label ?? this.label,
      targetDeviceKeys: targetDeviceKeys ?? this.targetDeviceKeys,
      enabled: enabled ?? this.enabled,
      minIntervalSeconds: minIntervalSeconds ?? this.minIntervalSeconds,
      privacyFilter: privacyFilter ?? this.privacyFilter,
      autoContrast: autoContrast ?? this.autoContrast,
      algorithm: algorithm ?? this.algorithm,
      refreshMode: refreshMode ?? this.refreshMode,
      onlyOnUpdate: onlyOnUpdate ?? this.onlyOnUpdate,
      lastSentByTargetMs: lastSentByTargetMs ?? this.lastSentByTargetMs,
      lastContentKeyByTarget:
          lastContentKeyByTarget ?? this.lastContentKeyByTarget,
      pendingTargets: pendingTargets ?? this.pendingTargets,
    );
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

  /// Returns all configured target keys whose debounce interval has elapsed at [nowMs].
  List<String> dueTargets(int nowMs) {
    if (!enabled || targetDeviceKeys.isEmpty) return const [];
    final minMs = minIntervalSeconds.clamp(10, 86400) * 1000;
    return targetDeviceKeys
        .where((key) {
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
    'privacyFilter': privacyFilter.name,
    'autoContrast': autoContrast,
    'algorithm': algorithm,
    'refreshMode': refreshMode,
    'onlyOnUpdate': onlyOnUpdate,
    'lastSentByTargetMs': lastSentByTargetMs,
    'lastContentKeyByTarget': lastContentKeyByTarget,
    'pendingTargets': pendingTargets.toList(growable: false),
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
      privacyFilter: MirrorPrivacyFilter.values.firstWhere(
        (p) => p.name == privacyStr,
        orElse: () => MirrorPrivacyFilter.icon,
      ),
      autoContrast: (json['autoContrast'] as bool?) ?? false,
      algorithm: (json['algorithm'] as String?) ?? 'floyd_steinberg',
      refreshMode: (json['refreshMode'] as String?) ?? 'full',
      onlyOnUpdate: (json['onlyOnUpdate'] as bool?) ?? true,
      lastSentByTargetMs: sentMap,
      lastContentKeyByTarget: contentMap,
      pendingTargets: pending,
    );
  }
}

/// Persistence adapter for [MirrorRuleStore].
abstract class MirrorRulePersistence {
  Future<String?> loadJson();
  Future<void> saveJson(String json);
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

  Future<void> load() async {
    await _reloadIntoMap();
    if (_disposed) return;
    _loaded = true;
    _safeNotify();
  }

  Future<void> _persist() async {
    final encoded = jsonEncode(
      _rules.values.map((r) => r.toJson()).toList(growable: false),
    );
    await _persistence.saveJson(encoded);
  }

  Future<void> _mutate(void Function() fn) async {
    if (_loaded) {
      await _reloadIntoMap();
      if (_disposed) return;
    }
    fn();
    _safeNotify();
    await _persist();
  }

  Future<void> upsert(MirrorRule rule) => _mutate(() {
    _rules[rule.id] = rule;
  });

  Future<void> remove(String id) => _mutate(() {
    _rules.remove(id);
  });

  Future<void> setEnabled(String id, bool enabled) => _mutate(() {
    final existing = _rules[id];
    if (existing == null) return;
    _rules[id] = existing.copyWith(enabled: enabled);
  });

  /// Records a completed send against the latest persisted state without
  /// resurrecting a removed rule, re-enabling a disabled rule, or overwriting
  /// a newer send timestamp.
  Future<void> recordSent(
    String id,
    String targetKey,
    int nowMs, {
    String? contentKey,
  }) => _mutate(() {
    final existing = _rules[id];
    if (existing == null || !existing.targetDeviceKeys.contains(targetKey)) {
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
    final nextPending = Set<String>.of(existing.pendingTargets)
      ..remove(targetKey);
    _rules[id] = existing.copyWith(
      lastSentByTargetMs: nextMap,
      lastContentKeyByTarget: nextContent,
      pendingTargets: nextPending,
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
  Future<void> clearPending(String id, String targetKey) => _mutate(() {
    final existing = _rules[id];
    if (existing == null || !existing.pendingTargets.contains(targetKey)) {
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
