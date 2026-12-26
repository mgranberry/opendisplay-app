import 'dart:async';

import 'package:flutter/foundation.dart';

import '../android/mirror_rules.dart';

@immutable
class MirrorRuleTargetOption {
  const MirrorRuleTargetOption({
    required this.deviceKey,
    required this.friendlyName,
  });

  final String deviceKey;
  final String friendlyName;
}

String formatMirrorInterval(int seconds) {
  if (seconds >= 3600 && seconds % 3600 == 0) {
    return '${seconds ~/ 3600}h';
  }
  final mins = seconds ~/ 60;
  return mins >= 1 ? '${mins}m' : '${seconds}s';
}

String formatMirrorLastSent(int? lastSentAtMs, {int? nowMs}) {
  if (lastSentAtMs == null) return 'Not sent yet';
  final now = nowMs ?? DateTime.now().millisecondsSinceEpoch;
  final deltaSec = ((now - lastSentAtMs) / 1000).floor().clamp(0, 86400 * 30);
  if (deltaSec < 60) return 'Sent ${deltaSec}s ago';
  final mins = deltaSec ~/ 60;
  if (mins < 60) return 'Sent ${mins}m ago';
  return 'Sent ${mins ~/ 60}h ago';
}

String formatRuleStatusLine(MirrorRule rule, {int? nowMs}) {
  final parts = <String>[
    rule.watchRegion != null
        ? 'Watch region'
        : (rule.onlyOnUpdate ? 'On change' : 'Always'),
    'Min ${formatMirrorInterval(rule.minIntervalSeconds)}',
    if (rule.maxIntervalSeconds != null)
      'Heartbeat ${formatMirrorInterval(rule.maxIntervalSeconds!)}',
    rule.refreshMode != 'full' && rule.fullRefreshEvery > 0
        ? '${rule.refreshMode} (full/${rule.fullRefreshEvery})'
        : rule.refreshMode,
    formatMirrorLastSent(rule.lastSentAtMs, nowMs: nowMs),
  ];
  return parts.join(' · ');
}

/// Explicit phase state for the optional live preview inside
/// `MirrorRuleConfigSheet`.
sealed class MirrorRulePreviewState {
  const MirrorRulePreviewState();
}

final class MirrorRulePreviewIdle extends MirrorRulePreviewState {
  const MirrorRulePreviewIdle();
}

final class MirrorRulePreviewLoading extends MirrorRulePreviewState {
  const MirrorRulePreviewLoading();
}

final class MirrorRulePreviewReady extends MirrorRulePreviewState {
  const MirrorRulePreviewReady(this.pngBytes);

  final Uint8List pngBytes;
}

final class MirrorRulePreviewFailed extends MirrorRulePreviewState {
  const MirrorRulePreviewFailed();
}

/// Single-owner form controller for `MirrorRuleConfigSheet`.
///
/// Owns all mutable rule-editing state and fences async preview loads with a
/// monotonic generation token plus `_disposed` guard.
class MirrorRuleConfigController extends ChangeNotifier {
  MirrorRuleConfigController({
    required MirrorRule initialRule,
    Uint8List? initialPreviewPng,
    Future<Uint8List?> Function()? loadPreview,
  }) : _baseRule = initialRule,
       _selectedTargets = Set<String>.of(initialRule.targetDeviceKeys),
       _minIntervalSeconds = initialRule.minIntervalSeconds,
       _maxIntervalSeconds = initialRule.maxIntervalSeconds,
       _watchRegion = initialRule.watchRegion,
       _refreshMode = initialRule.refreshMode,
       _fullRefreshEvery = initialRule.fullRefreshEvery,
       _previewLoader = loadPreview,
       _previewState = initialPreviewPng != null
           ? MirrorRulePreviewReady(initialPreviewPng)
           : const MirrorRulePreviewIdle() {
    if (initialPreviewPng == null && _previewLoader != null) {
      unawaited(fetchPreview());
    }
  }

  MirrorRule _baseRule;
  Future<Uint8List?> Function()? _previewLoader;

  final Set<String> _selectedTargets;
  int _minIntervalSeconds;
  int? _maxIntervalSeconds;
  WatchRegion? _watchRegion;
  String _refreshMode;
  int _fullRefreshEvery;
  MirrorRulePreviewState _previewState;
  int _previewGeneration = 0;
  bool _disposed = false;

  Set<String> get selectedTargets => Set<String>.unmodifiable(_selectedTargets);
  int get minIntervalSeconds => _minIntervalSeconds;
  int? get maxIntervalSeconds => _maxIntervalSeconds;
  WatchRegion? get watchRegion => _watchRegion;
  String get refreshMode => _refreshMode;
  int get fullRefreshEvery => _fullRefreshEvery;
  MirrorRulePreviewState get previewState => _previewState;

  void _notifyIfAlive() {
    if (!_disposed) notifyListeners();
  }

  void toggleTarget(String deviceKey, bool checked) {
    if (_disposed) return;
    if (checked) {
      _selectedTargets.add(deviceKey);
    } else {
      _selectedTargets.remove(deviceKey);
    }
    _notifyIfAlive();
  }

  void clearWatchRegion() {
    if (_disposed) return;
    _watchRegion = null;
    _notifyIfAlive();
  }

  void enableWatchRegion() {
    if (_disposed) return;
    _watchRegion ??= WatchRegion.topHalf;
    // Pair watch region with a sensible 5m heartbeat by default so scrolling
    // graphs still refresh cleanly.
    _maxIntervalSeconds ??= 300;
    _notifyIfAlive();
  }

  void setWatchRegion(WatchRegion region) {
    if (_disposed) return;
    _watchRegion = region;
    _notifyIfAlive();
  }

  void setMinIntervalSeconds(int seconds) {
    if (_disposed) return;
    _minIntervalSeconds = seconds;
    _notifyIfAlive();
  }

  void setMaxIntervalSeconds(int? seconds) {
    if (_disposed) return;
    _maxIntervalSeconds = seconds;
    _notifyIfAlive();
  }

  void setRefreshMode(String mode) {
    if (_disposed) return;
    _refreshMode = mode;
    _notifyIfAlive();
  }

  void setFullRefreshEvery(int count) {
    if (_disposed) return;
    _fullRefreshEvery = count;
    _notifyIfAlive();
  }

  void syncWidget({
    required MirrorRule rule,
    Uint8List? previewPng,
    Future<Uint8List?> Function()? loadPreview,
  }) {
    if (_disposed) return;
    _baseRule = rule;
    _previewLoader = loadPreview;
    if (previewPng != null && _previewState is! MirrorRulePreviewReady) {
      _previewGeneration++;
      _previewState = MirrorRulePreviewReady(previewPng);
    }
  }

  Future<void> fetchPreview({bool force = false}) async {
    final loader = _previewLoader;
    if (_disposed ||
        loader == null ||
        (!force && _previewState is MirrorRulePreviewLoading)) {
      return;
    }
    final gen = ++_previewGeneration;
    _previewState = const MirrorRulePreviewLoading();
    _notifyIfAlive();
    try {
      final png = await loader();
      if (_disposed || gen != _previewGeneration) return;
      _previewState = png != null
          ? MirrorRulePreviewReady(png)
          : const MirrorRulePreviewIdle();
      _notifyIfAlive();
    } catch (_) {
      if (_disposed || gen != _previewGeneration) return;
      _previewState = const MirrorRulePreviewFailed();
      _notifyIfAlive();
    }
  }

  MirrorRule buildUpdatedRule() {
    final targetList = _selectedTargets.toList(growable: false);
    final effectiveMax =
        (_maxIntervalSeconds != null &&
            _maxIntervalSeconds! < _minIntervalSeconds)
        ? _minIntervalSeconds
        : _maxIntervalSeconds;
    return _baseRule.copyWith(
      targetDeviceKeys: targetList,
      enabled: targetList.isNotEmpty ? _baseRule.enabled : false,
      minIntervalSeconds: _minIntervalSeconds,
      maxIntervalSeconds: effectiveMax,
      clearMaxInterval: effectiveMax == null,
      watchRegion: _watchRegion,
      clearWatchRegion: _watchRegion == null,
      onlyOnUpdate: true,
      refreshMode: _refreshMode,
      fullRefreshEvery: _refreshMode == 'full' ? 0 : _fullRefreshEvery,
    );
  }

  @override
  void dispose() {
    _disposed = true;
    _previewGeneration++;
    super.dispose();
  }
}
