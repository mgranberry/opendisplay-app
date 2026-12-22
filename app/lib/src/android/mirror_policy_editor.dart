import 'dart:async';

import '../mock/studio_mocks.dart';
import 'mirror_rules.dart';

/// Single authoritative owner of Studio mirror policy hydration, serialized
/// optimistic-concurrency persistence, and external commit synchronization
/// (`OD-161`, `OD-145`).
///
/// Zero UI, preview-cache, or scheduler dependencies.
class MirrorPolicyEditor {
  MirrorPolicyEditor({
    required this.ruleStore,
    required this.mocks,
    required this.onChanged,
  });

  final MirrorRuleStore ruleStore;
  final StudioMockStore mocks;
  final void Function() onChanged;

  bool _hydrated = false;
  bool _disposed = false;
  MirrorPolicy? _lastSavedPolicy;
  MirrorPolicy? _pendingPolicySave;
  MirrorPolicy? _queuedPolicySave;
  int _editorPolicyGeneration = 0;

  bool get isHydrated => _hydrated;
  int get editorPolicyGeneration => _editorPolicyGeneration;
  bool get hasPendingSave => _pendingPolicySave != null;

  /// Hydrates persisted mirror policy silently in one step BEFORE arming
  /// [isHydrated] so opening a preconfigured store emits zero policy writes
  /// (`OD-145` #1).
  Future<void> loadPersistedPolicy() async {
    final policy = await ruleStore.loadPolicy();
    if (_disposed) return;
    mocks.hydrateMirrorPolicy(
      notificationsEnabled: policy.notificationsEnabled,
      widgetsEnabled: policy.widgetsEnabled,
      privacyFilter: policy.privacyFilter,
      notify: false,
    );
    _lastSavedPolicy = policy;
    _pendingPolicySave = null;
    _queuedPolicySave = null;
    _editorPolicyGeneration = policy.generation > 0
        ? policy.generation
        : ruleStore.policyGeneration;
    _hydrated = true;
    onChanged();
  }

  /// Persists `StudioMockStore` policy edits with captured optimistic
  /// concurrency, serializing rapid consecutive edits so each save advances
  /// [_editorPolicyGeneration] from its own acknowledged commit.
  void onMocksChanged() {
    if (_disposed || !_hydrated) return;
    final policy = MirrorPolicy(
      notificationsEnabled: mocks.mirrorNotificationsEnabled,
      widgetsEnabled: mocks.widgetMirrorEnabled,
      privacyFilter: mocks.privacyFilter,
      generation: _editorPolicyGeneration,
    );
    final latestTarget =
        _queuedPolicySave ?? _pendingPolicySave ?? _lastSavedPolicy;
    if (policy == latestTarget) return;

    if (_pendingPolicySave != null) {
      _queuedPolicySave = policy;
      return;
    }
    _startPolicySave(policy);
  }

  /// Syncs externally committed policy generations from the Rust store when no
  /// local save is in flight.
  void syncExternalCommitIfIdle() {
    if (_disposed ||
        !_hydrated ||
        _pendingPolicySave != null ||
        !ruleStore.usesRustEngine ||
        ruleStore.policyGeneration <= 0 ||
        ruleStore.policyGeneration == _editorPolicyGeneration) {
      return;
    }
    final committed = ruleStore.currentPolicy;
    mocks.hydrateMirrorPolicy(
      notificationsEnabled: committed.notificationsEnabled,
      widgetsEnabled: committed.widgetsEnabled,
      privacyFilter: committed.privacyFilter,
      notify: false,
    );
    _lastSavedPolicy = committed;
    _editorPolicyGeneration = ruleStore.policyGeneration;
  }

  void _startPolicySave(MirrorPolicy policy) {
    _pendingPolicySave = policy;
    final expectedGen = _editorPolicyGeneration;
    unawaited(
      ruleStore
          .savePolicy(
            policy.copyWith(generation: expectedGen),
            expectedPolicyGeneration: expectedGen > 0 ? expectedGen : null,
          )
          .then((_) {
            if (_disposed) return;
            _editorPolicyGeneration = ruleStore.policyGeneration;
            _lastSavedPolicy = policy.copyWith(
              generation: _editorPolicyGeneration,
            );
            _pendingPolicySave = null;
            final next = _queuedPolicySave;
            _queuedPolicySave = null;
            if (next != null && next != _lastSavedPolicy) {
              _startPolicySave(next);
            }
          })
          .catchError((_) async {
            if (_disposed) return;
            _pendingPolicySave = null;
            _queuedPolicySave = null;
            await loadPersistedPolicy();
          }),
    );
  }

  void dispose() {
    _disposed = true;
    _pendingPolicySave = null;
    _queuedPolicySave = null;
  }
}
