import 'dart:convert';

import 'package:flutter/foundation.dart';
import 'package:flutter/services.dart';

import '../mock/studio_mocks.dart';

enum MirrorRuleKind { notification, widget }

/// Persisted auto-mirror rule for either an Android notification package
/// (e.g., `com.dexcom.g7`) or a bound `AppWidgetHost` widget ID.
@immutable
class MirrorRule {
  const MirrorRule({
    required this.id,
    required this.kind,
    required this.sourceId,
    required this.label,
    required this.targetDeviceKey,
    this.enabled = true,
    this.minIntervalSeconds = 300,
    this.privacyFilter = MirrorPrivacyFilter.full,
    this.autoContrast = false,
    this.algorithm = 'floyd_steinberg',
    this.lastSentAtMs,
  });

  final String id;
  final MirrorRuleKind kind;
  final String sourceId;
  final String label;
  final String? targetDeviceKey;
  final bool enabled;
  final int minIntervalSeconds;
  final MirrorPrivacyFilter privacyFilter;
  final bool autoContrast;
  final String algorithm;
  final int? lastSentAtMs;

  static String notificationId(String packageName) => 'notif:$packageName';
  static String widgetId(int appWidgetId) => 'widget:$appWidgetId';

  MirrorRule copyWith({
    String? label,
    String? targetDeviceKey,
    bool clearTarget = false,
    bool? enabled,
    int? minIntervalSeconds,
    MirrorPrivacyFilter? privacyFilter,
    bool? autoContrast,
    String? algorithm,
    int? lastSentAtMs,
    bool clearLastSent = false,
  }) {
    return MirrorRule(
      id: id,
      kind: kind,
      sourceId: sourceId,
      label: label ?? this.label,
      targetDeviceKey: clearTarget
          ? null
          : (targetDeviceKey ?? this.targetDeviceKey),
      enabled: enabled ?? this.enabled,
      minIntervalSeconds: minIntervalSeconds ?? this.minIntervalSeconds,
      privacyFilter: privacyFilter ?? this.privacyFilter,
      autoContrast: autoContrast ?? this.autoContrast,
      algorithm: algorithm ?? this.algorithm,
      lastSentAtMs: clearLastSent ? null : (lastSentAtMs ?? this.lastSentAtMs),
    );
  }

  /// Returns `true` iff this rule is enabled, bound to a target device, and its
  /// minimum debounce interval has elapsed at [nowMs].
  bool isDue(int nowMs) {
    if (!enabled || targetDeviceKey == null || targetDeviceKey!.isEmpty) {
      return false;
    }
    final last = lastSentAtMs;
    if (last == null) return true;
    final minMs = minIntervalSeconds.clamp(10, 86400) * 1000;
    return nowMs - last >= minMs;
  }

  Map<String, Object?> toJson() => {
    'id': id,
    'kind': kind.name,
    'sourceId': sourceId,
    'label': label,
    'targetDeviceKey': targetDeviceKey,
    'enabled': enabled,
    'minIntervalSeconds': minIntervalSeconds,
    'privacyFilter': privacyFilter.name,
    'autoContrast': autoContrast,
    'algorithm': algorithm,
    'lastSentAtMs': lastSentAtMs,
  };

  factory MirrorRule.fromJson(Map<String, Object?> json) {
    final kindStr = json['kind'] as String? ?? 'notification';
    final privacyStr = json['privacyFilter'] as String? ?? 'full';
    return MirrorRule(
      id: (json['id'] as String?) ?? '',
      kind: kindStr == 'widget'
          ? MirrorRuleKind.widget
          : MirrorRuleKind.notification,
      sourceId: (json['sourceId'] as String?) ?? '',
      label: (json['label'] as String?) ?? 'Rule',
      targetDeviceKey: json['targetDeviceKey'] as String?,
      enabled: (json['enabled'] as bool?) ?? true,
      minIntervalSeconds: ((json['minIntervalSeconds'] as num?)?.toInt() ?? 300)
          .clamp(10, 86400),
      privacyFilter: MirrorPrivacyFilter.values.firstWhere(
        (p) => p.name == privacyStr,
        orElse: () => MirrorPrivacyFilter.icon,
      ),
      autoContrast: (json['autoContrast'] as bool?) ?? false,
      algorithm: (json['algorithm'] as String?) ?? 'floyd_steinberg',
      lastSentAtMs: (json['lastSentAtMs'] as num?)?.toInt(),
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

/// Stores and debounces persistent notification and AppWidget auto-mirror rules.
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

  Future<void> load() async {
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
    _loaded = true;
    _safeNotify();
  }

  Future<void> _persist() async {
    final encoded = jsonEncode(
      _rules.values.map((r) => r.toJson()).toList(growable: false),
    );
    await _persistence.saveJson(encoded);
  }

  Future<void> upsert(MirrorRule rule) async {
    _rules[rule.id] = rule;
    _safeNotify();
    await _persist();
  }

  Future<void> remove(String id) async {
    if (_rules.remove(id) == null) return;
    _safeNotify();
    await _persist();
  }

  Future<void> setEnabled(String id, bool enabled) async {
    final existing = _rules[id];
    if (existing == null) return;
    _rules[id] = existing.copyWith(enabled: enabled);
    _safeNotify();
    await _persist();
  }

  Future<void> recordSent(String id, int nowMs) async {
    final existing = _rules[id];
    if (existing == null) return;
    _rules[id] = existing.copyWith(lastSentAtMs: nowMs);
    _safeNotify();
    await _persist();
  }

  @override
  void dispose() {
    _disposed = true;
    super.dispose();
  }
}
