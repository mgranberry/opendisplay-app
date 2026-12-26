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

part 'mirror_frame_inspection.dart';
part 'mirror_rule_models.dart';
part 'mirror_rule_persistence.dart';
part 'mirror_rule_mutations.dart';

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

final class _EngineBootstrapError extends _MirrorStoreEngine {
  const _EngineBootstrapError({this.storePath});
  final String? storePath;
}

final class _EngineFailedClosed extends _MirrorStoreEngine {
  const _EngineFailedClosed();
}

sealed class _MirrorStoreLifecycle {
  const _MirrorStoreLifecycle();
}

final class _StoreLoading extends _MirrorStoreLifecycle {
  const _StoreLoading();
}

final class _StoreLoaded extends _MirrorStoreLifecycle {
  const _StoreLoaded();
}

final class _StoreDisposed extends _MirrorStoreLifecycle {
  const _StoreDisposed({required this.wasLoaded});
  final bool wasLoaded;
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
  MirrorPolicy _cachedPolicy = const MirrorPolicy(
    notificationsEnabled: false,
    widgetsEnabled: false,
    privacyFilter: MirrorPrivacyFilter.icon,
  );
  int? _nextGlobalWakeAtMs;
  final Map<String, MirrorRule> _rules = {};
  final Map<String, Map<String, Object?>> _boardsJson = {};
  final Map<String, int> _boardGenerations = {};
  _MirrorStoreLifecycle _lifecycle = const _StoreLoading();
  bool get _disposed => _lifecycle is _StoreDisposed;

  bool get _isPermanentlyFailedClosed => _engine is _EngineFailedClosed;
  String? get _activeRustPath => switch (_engine) {
    _EngineRustReady(:final storePath) => storePath,
    _ => null,
  };

  @override
  bool get isLoaded => switch (_lifecycle) {
    _StoreLoading() => false,
    _StoreLoaded() => true,
    _StoreDisposed(:final wasLoaded) => wasLoaded,
  };
  @override
  bool get isFailedClosed =>
      _engine is _EngineFailedClosed || _engine is _EngineBootstrapError;
  @override
  bool get usesRustEngine => switch (_engine) {
    _EngineRustReady() => true,
    _EnginePending(:final storePath) =>
      storePath != null && storePath.isNotEmpty,
    _EngineBootstrapError() || _EngineFailedClosed() => false,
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

  @override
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
      case _EngineFailedClosed():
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
        case MirrorBootstrapStatus.error:
          // Fail closed; legacy JSON mirror rule fallback has been removed.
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
      final prevGen = _stateGeneration;
      final wasLoaded = isLoaded;
      _applyCommittedRustDocument(doc);
      _lifecycle = const _StoreLoaded();
      if (_stateGeneration != prevGen || !wasLoaded) {
        _safeNotify();
        unawaited(_persistence.reconcileMirrorSchedule(_stateGeneration));
      }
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
    }
    if (_disposed) return;
    _lifecycle = const _StoreLoaded();
    _safeNotify();
  });

  /// Loads the persisted [MirrorPolicy] from the single-writer Rust store.
  /// Any read/bootstrap error fails closed (disabled + icon-only).
  @override
  Future<MirrorPolicy> loadPolicy() => _withPersistenceLock(() async {
    const failClosedPolicy = MirrorPolicy(
      notificationsEnabled: false,
      widgetsEnabled: false,
      privacyFilter: MirrorPrivacyFilter.icon,
    );
    if (_isPermanentlyFailedClosed) {
      return failClosedPolicy;
    }
    final wasInitialized = _engine is _EngineRustReady;
    if (await _ensureRustReady()) {
      if (wasInitialized) {
        try {
          await _refreshRustSnapshot();
        } catch (_) {
          return failClosedPolicy;
        }
      }
      return _cachedPolicy;
    }
    return failClosedPolicy;
  });

  @override
  Future<void> savePolicy(
    MirrorPolicy policy, {
    int? expectedPolicyGeneration,
  }) => _savePolicyImpl(
    policy,
    expectedPolicyGeneration: expectedPolicyGeneration,
  );

  Future<void> saveBoard(
    String boardId,
    Map<String, Object?> boardJson, {
    int? expectedBoardGeneration,
  }) => _saveBoardImpl(
    boardId,
    boardJson,
    expectedBoardGeneration: expectedBoardGeneration,
  );

  Future<void> removeBoard(String boardId, {int? expectedBoardGeneration}) =>
      _removeBoardImpl(
        boardId,
        expectedBoardGeneration: expectedBoardGeneration,
      );

  Future<void> updateBoardMetadata(
    String boardId,
    List<String> notificationPackages, {
    int? expectedBoardGeneration,
  }) => _updateBoardMetadataImpl(
    boardId,
    notificationPackages,
    expectedBoardGeneration: expectedBoardGeneration,
  );

  Future<void> recordPackageEvent(String packageName) =>
      _recordPackageEventImpl(packageName);

  /// Atomically imports any unacknowledged native demand inbox entries into
  /// Rust's single-writer store, and ONLY acknowledges the native inbox AFTER
  /// Rust commits (`OD-146`).
  Future<int> importNativeDemandInbox() => _importNativeDemandInboxImpl();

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
  }) => _claimAttemptImpl(
    ruleId,
    targetKey,
    claimTtlMs: claimTtlMs,
    force: force,
    expectedCheckpointVersion: expectedCheckpointVersion,
  );

  @override
  Future<bool> validateClaim(int attemptId) => _validateClaimImpl(attemptId);

  @override
  Future<bool> completeClaimSent(
    int attemptId, {
    String? contentKey,
    bool usedFullRefresh = true,
  }) => _completeClaimSentImpl(
    attemptId,
    contentKey: contentKey,
    usedFullRefresh: usedFullRefresh,
  );

  @override
  Future<bool> completeClaimUnchanged(int attemptId) =>
      _completeClaimUnchangedImpl(attemptId);

  @override
  Future<void> completeClaimFailed(int attemptId) =>
      _completeClaimFailedImpl(attemptId);

  @override
  Future<void> completeClaimDeferred(
    int attemptId, {
    int retryDelayMs = 5000,
  }) => _completeClaimDeferredImpl(attemptId, retryDelayMs: retryDelayMs);

  @override
  Future<void> releaseClaim(int attemptId) => _releaseClaimImpl(attemptId);

  /// Merges configuration fields from [rule] into any existing rule via the
  /// authoritative Rust store while preserving live runtime checkpoints.
  @override
  Future<void> upsert(MirrorRule rule) => _upsertImpl(rule);

  @override
  Future<void> remove(String id, {int? expectedRevision}) =>
      _removeImpl(id, expectedRevision: expectedRevision);

  @override
  Future<void> setEnabled(String id, bool enabled, {int? expectedRevision}) =>
      _setEnabledImpl(id, enabled, expectedRevision: expectedRevision);

  /// Records a completed send against the authoritative Rust store without
  /// resurrecting a removed rule or overwriting a newer revision/timestamp.
  Future<void> recordSent(
    String id,
    String targetKey,
    int nowMs, {
    String? contentKey,
    bool usedFullRefresh = true,
    int? expectedRevision,
    int? expectedSourceSeq,
  }) => _recordSentImpl(
    id,
    targetKey,
    contentKey: contentKey,
    usedFullRefresh: usedFullRefresh,
    expectedRevision: expectedRevision,
  );

  /// Records a failed upload for [targetKey] so out-of-range devices back off
  /// (`2m -> 5m -> 15m`) instead of hammering BLE connects on every trigger.
  Future<void> recordFailed(
    String id,
    String targetKey,
    int nowMs, {
    int? expectedRevision,
  }) => _recordFailedImpl(id, targetKey, expectedRevision: expectedRevision);

  /// Marks [targetKeys] as having queued updates waiting for cooldown expiry.
  Future<void> markPending(String id, Iterable<String> targetKeys) =>
      _markPendingImpl(id, targetKeys);

  /// Removes [targetKey] from pendingTargets (e.g., when skipped as unchanged).
  Future<void> clearPending(
    String id,
    String targetKey, {
    int? expectedRevision,
    int? expectedSourceSeq,
  }) => _clearPendingImpl(
    id,
    targetKey,
    expectedRevision: expectedRevision,
    expectedSourceSeq: expectedSourceSeq,
  );

  @override
  void dispose() {
    _lifecycle = _StoreDisposed(wasLoaded: isLoaded);
    super.dispose();
  }
}
