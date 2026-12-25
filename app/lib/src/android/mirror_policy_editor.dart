import 'dart:async';

import '../mock/studio_mocks.dart';
import 'mirror_rules.dart';

/// Closed state algebra for [MirrorPolicyEditor] (`OD-161`).
///
/// Exhaustive `switch` checks enforce at compile time that:
/// - uninitialized and disposed editors can never initiate a save or external sync;
/// - at most one save is ever in flight (`_Saving` coalesces follow-up edits);
/// - disposed editors can never transition back to a live state.
sealed class _PolicyEditorState {
  const _PolicyEditorState();
}

final class _Uninitialized extends _PolicyEditorState {
  const _Uninitialized();
}

final class _Idle extends _PolicyEditorState {
  const _Idle({required this.lastSaved, required this.generation});

  final MirrorPolicy lastSaved;
  final int generation;
}

final class _Saving extends _PolicyEditorState {
  const _Saving({
    required this.lastSaved,
    required this.inFlight,
    required this.generation,
    this.queued,
  });

  final MirrorPolicy lastSaved;
  final MirrorPolicy inFlight;
  final int generation;
  final MirrorPolicy? queued;
}

final class _Disposed extends _PolicyEditorState {
  const _Disposed();
}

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

  _PolicyEditorState _state = const _Uninitialized();

  bool get isHydrated => switch (_state) {
    _Idle() || _Saving() => true,
    _Uninitialized() || _Disposed() => false,
  };

  int get editorPolicyGeneration => switch (_state) {
    _Idle(:final generation) || _Saving(:final generation) => generation,
    _Uninitialized() || _Disposed() => 0,
  };

  bool get hasPendingSave => _state is _Saving;

  /// Hydrates persisted mirror policy silently in one step BEFORE transitioning
  /// out of [_Uninitialized] so opening a preconfigured store emits zero policy
  /// writes (`OD-145` #1). Never clobbers an active [_Saving] state unless
  /// explicitly reverting a failed save.
  Future<void> loadPersistedPolicy({bool revertFailedSave = false}) async {
    if (_state is _Disposed || (!revertFailedSave && _state is _Saving)) return;
    final policy = await ruleStore.loadPolicy();
    if (_state is _Disposed || (!revertFailedSave && _state is _Saving)) return;
    mocks.hydrateMirrorPolicy(
      notificationsEnabled: policy.notificationsEnabled,
      widgetsEnabled: policy.widgetsEnabled,
      privacyFilter: policy.privacyFilter,
      notify: false,
    );
    final gen = policy.generation > 0
        ? policy.generation
        : ruleStore.policyGeneration;
    _state = _Idle(lastSaved: policy, generation: gen);
    onChanged();
  }

  /// Persists `StudioMockStore` policy edits with captured optimistic
  /// concurrency, serializing rapid consecutive edits so each save advances
  /// [editorPolicyGeneration] from its own acknowledged commit.
  void onMocksChanged() {
    switch (_state) {
      case _Uninitialized() || _Disposed():
        return;
      case _Idle(:final lastSaved, :final generation):
        final policy = _snapshotMocksPolicy(generation);
        if (policy == lastSaved) return;
        _startPolicySave(
          lastSaved: lastSaved,
          policy: policy,
          generation: generation,
        );
      case _Saving(
        :final lastSaved,
        :final inFlight,
        :final generation,
        :final queued,
      ):
        final policy = _snapshotMocksPolicy(generation);
        final latestTarget = queued ?? inFlight;
        if (policy == latestTarget) return;
        _state = _Saving(
          lastSaved: lastSaved,
          inFlight: inFlight,
          generation: generation,
          queued: policy,
        );
    }
  }

  /// Syncs externally committed policy generations from the Rust store when idle.
  void syncExternalCommitIfIdle() {
    switch (_state) {
      case _Uninitialized() || _Saving() || _Disposed():
        return;
      case _Idle(:final generation):
        if (!ruleStore.usesRustEngine ||
            ruleStore.policyGeneration <= 0 ||
            ruleStore.policyGeneration == generation) {
          return;
        }
        final committed = ruleStore.currentPolicy;
        mocks.hydrateMirrorPolicy(
          notificationsEnabled: committed.notificationsEnabled,
          widgetsEnabled: committed.widgetsEnabled,
          privacyFilter: committed.privacyFilter,
          notify: false,
        );
        _state = _Idle(
          lastSaved: committed,
          generation: ruleStore.policyGeneration,
        );
    }
  }

  MirrorPolicy _snapshotMocksPolicy(int generation) => MirrorPolicy(
    notificationsEnabled: mocks.mirrorNotificationsEnabled,
    widgetsEnabled: mocks.widgetMirrorEnabled,
    privacyFilter: mocks.privacyFilter,
    generation: generation,
  );

  void _startPolicySave({
    required MirrorPolicy lastSaved,
    required MirrorPolicy policy,
    required int generation,
  }) {
    _state = _Saving(
      lastSaved: lastSaved,
      inFlight: policy,
      generation: generation,
    );
    unawaited(
      ruleStore
          .savePolicy(
            policy.copyWith(generation: generation),
            expectedPolicyGeneration: generation > 0 ? generation : null,
          )
          .then((_) async {
            if (ruleStore.isFailedClosed) {
              if (_state is _Disposed) return;
              await loadPersistedPolicy(revertFailedSave: true);
              return;
            }
            switch (_state) {
              case _Disposed() || _Uninitialized() || _Idle():
                return;
              case _Saving(:final inFlight, :final queued):
                final nextGen = ruleStore.policyGeneration;
                final committed = inFlight.copyWith(generation: nextGen);
                if (queued != null && queued != committed) {
                  _startPolicySave(
                    lastSaved: committed,
                    policy: queued.copyWith(generation: nextGen),
                    generation: nextGen,
                  );
                } else {
                  _state = _Idle(lastSaved: committed, generation: nextGen);
                }
            }
          })
          .catchError((_) async {
            if (_state is _Disposed) return;
            await loadPersistedPolicy(revertFailedSave: true);
          }),
    );
  }

  void dispose() {
    _state = const _Disposed();
  }
}
