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


part 'mirror_rule_models.dart';
part 'mirror_rule_persistence.dart';
/// Stores and debounces persistent multi-target notification and AppWidget
/// auto-mirror rules. When backed by a Rust `mirror_state_v1.json` store path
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
  }) {
    // Capture the expected base generation at call time (BEFORE entering the
    // persistence queue) and prefer the policy snapshot's own immutable
    // generation so a subsequent load()/refresh cannot silently authorize a
    // stale policy object (`OD-145` #1a).
    final capturedExpGen =
        expectedPolicyGeneration ??
        (policy.generation > 0
            ? policy.generation
            : (_policyGeneration > 0 ? _policyGeneration : null));
    return _mutate({
      'op': 'setPolicy',
      'notifications_enabled': policy.notificationsEnabled,
      'widgets_enabled': policy.widgetsEnabled,
      'privacy_filter': policy.privacyFilter.name,
      'expected_policy_generation': ?capturedExpGen,
    });
  }

  Future<void> saveBoard(
    String boardId,
    Map<String, Object?> boardJson, {
    int? expectedBoardGeneration,
  }) => _withPersistenceLock(() async {
    if (_isPermanentlyFailedClosed) return;
    if (await _ensureRustReady()) {
      await _runRustOp({
        'op': 'saveBoard',
        'board_id': boardId,
        'board_json': boardJson,
        'expected_board_generation': ?expectedBoardGeneration,
      });
    }
  });

  Future<void> removeBoard(
    String boardId, {
    int? expectedBoardGeneration,
  }) => _withPersistenceLock(() async {
    if (_isPermanentlyFailedClosed) return;
    if (await _ensureRustReady()) {
      await _runRustOp({
        'op': 'removeBoard',
        'board_id': boardId,
        'expected_board_generation': ?expectedBoardGeneration,
      });
    }
  });

  Future<void> updateBoardMetadata(
    String boardId,
    List<String> notificationPackages, {
    int? expectedBoardGeneration,
  }) => _withPersistenceLock(() async {
    if (_isPermanentlyFailedClosed) return;
    if (await _ensureRustReady()) {
      await _runRustOp({
        'op': 'updateBoardMetadata',
        'board_id': boardId,
        'notification_packages': notificationPackages,
        'expected_board_generation': ?expectedBoardGeneration,
      });
    }
  });

  Future<void> recordPackageEvent(String packageName) =>
      _withPersistenceLock(() async {
        if (_isPermanentlyFailedClosed) return;
        if (await _ensureRustReady()) {
          await _runRustOp({
            'op': 'recordPackageEvent',
            'package_name': packageName,
          });
        }
      });

  /// Atomically imports any unacknowledged native demand inbox entries into
  /// Rust's single-writer store, and ONLY acknowledges the native inbox AFTER
  /// Rust commits (`OD-146`). Idempotent across duplicate readers or crash
  /// between Rust commit and native ack.
  Future<int> importNativeDemandInbox() => _withPersistenceLock(() async {
    if (_isPermanentlyFailedClosed) return 0;
    if (!await _ensureRustReady()) return 0;
    final inbox = await _persistence.readDemandInbox();
    if (_disposed || inbox == null || inbox.isEmpty) return 0;
    final res = await _runRustOp({
      'op': 'importDemandInbox',
      'epoch': inbox.epoch,
      'rescan_required': inbox.rescanRequired,
      'rescan_event_number': inbox.rescanEventNumber,
      'entries': [for (final e in inbox.entries) e.toRustEntryJson()],
    });
    if (_disposed || res == null) return 0;
    await _persistence.ackDemandInbox(
      epoch: inbox.epoch,
      ackedEntries: {
        for (final e in inbox.entries) e.packageName: e.eventNumber,
      },
      ackedRescanEventNumber: inbox.rescanRequired
          ? inbox.rescanEventNumber
          : 0,
    );
    return inbox.entries.length + (inbox.rescanRequired ? 1 : 0);
  });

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
  }) async {
    if (!usesRustEngine || !RustLib.instance.initialized) {
      return const MirrorClaimOutcome();
    }
    try {
      final res = await _runRustOp({
        'op': 'claimAttempt',
        'rule_id': ruleId,
        'target_key': targetKey,
        'claim_ttl_ms': ?claimTtlMs,
        'force': force,
        'expected_checkpoint_version': ?expectedCheckpointVersion,
      });
      final claimJson = res?['claim'];
      final deferredUntil = (res?['deferredUntilMs'] as num?)?.toInt();
      final reason = res?['rejectionReason'] as String?;
      return MirrorClaimOutcome(
        claim: claimJson is Map<String, Object?>
            ? MirrorAttemptClaim.fromJson(claimJson)
            : null,
        deferredUntilMs: deferredUntil,
        rejectionReason: reason,
      );
    } catch (err) {
      return MirrorClaimOutcome(rejectionReason: err.toString());
    }
  }

  @override
  Future<bool> validateClaim(int attemptId) async {
    if (!usesRustEngine || !RustLib.instance.initialized) return false;
    try {
      await _runRustOp({'op': 'validateClaim', 'attempt_id': attemptId});
      return true;
    } catch (_) {
      return false;
    }
  }

  @override
  Future<bool> completeClaimSent(
    int attemptId, {
    String? contentKey,
    bool usedFullRefresh = true,
  }) async {
    if (!usesRustEngine || !RustLib.instance.initialized) return false;
    try {
      await _runRustOp({
        'op': 'completeClaimSent',
        'attempt_id': attemptId,
        'content_key': ?contentKey,
        'used_full_refresh': usedFullRefresh,
      });
      return true;
    } catch (_) {
      return false;
    }
  }

  @override
  Future<bool> completeClaimUnchanged(int attemptId) async {
    if (!usesRustEngine || !RustLib.instance.initialized) return false;
    try {
      await _runRustOp({
        'op': 'completeClaimUnchanged',
        'attempt_id': attemptId,
      });
      return true;
    } catch (_) {
      return false;
    }
  }

  @override
  Future<void> completeClaimFailed(int attemptId) async {
    if (!usesRustEngine || !RustLib.instance.initialized) return;
    try {
      await _runRustOp({'op': 'completeClaimFailed', 'attempt_id': attemptId});
    } catch (_) {}
  }

  @override
  Future<void> completeClaimDeferred(
    int attemptId, {
    int retryDelayMs = 5000,
  }) async {
    if (!usesRustEngine || !RustLib.instance.initialized) return;
    try {
      await _runRustOp({
        'op': 'completeClaimDeferred',
        'attempt_id': attemptId,
        'retry_delay_ms': retryDelayMs,
      });
    } catch (_) {}
  }

  @override
  Future<void> releaseClaim(int attemptId) async {
    if (!usesRustEngine || !RustLib.instance.initialized) return;
    try {
      await _runRustOp({'op': 'releaseClaim', 'attempt_id': attemptId});
    } catch (_) {}
  }

  Future<void> _mutate(Map<String, Object?> rustOp) =>
      _withPersistenceLock(() async {
        if (_isPermanentlyFailedClosed) return;
        if (await _ensureRustReady()) {
          await _runRustOp(rustOp);
        }
      });

  /// Merges configuration fields from [rule] into any existing rule via the
  /// authoritative Rust store while preserving live runtime checkpoints.
  @override
  Future<void> upsert(MirrorRule rule) => _mutate({
    'op': 'upsertRule',
    'rule': {
      'id': rule.id,
      'kind': rule.kind.name,
      'sourceId': rule.sourceId,
      'label': rule.label,
      'targetDeviceKeys': rule.targetDeviceKeys,
      'enabled': rule.enabled,
      'minIntervalSeconds': rule.minIntervalSeconds,
      'maxIntervalSeconds': rule.maxIntervalSeconds,
      'watchRegion': rule.watchRegion?.toJson(),
      'privacyFilter': rule.privacyFilter.name,
      'autoContrast': rule.autoContrast,
      'algorithm': rule.algorithm,
      'refreshMode': rule.refreshMode,
      'fullRefreshEvery': rule.fullRefreshEvery,
      'onlyOnUpdate': rule.onlyOnUpdate,
      'baseRevision': rule.revision > 0 ? rule.revision : null,
    },
  });

  @override
  Future<void> remove(String id, {int? expectedRevision}) => _mutate({
    'op': 'removeRule',
    'id': id,
    'expected_revision': ?(expectedRevision ?? _rules[id]?.revision),
  });

  @override
  Future<void> setEnabled(
    String id,
    bool enabled, {
    int? expectedRevision,
  }) => _mutate({
    'op': 'setRuleEnabled',
    'id': id,
    'enabled': enabled,
    'expected_revision': ?(expectedRevision ?? _rules[id]?.revision),
  });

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
  }) => _mutate({
    'op': 'recordSentDirect',
    'id': id,
    'target_key': targetKey,
    'content_key': ?contentKey,
    'used_full_refresh': usedFullRefresh,
    'expected_revision': ?expectedRevision,
  });

  /// Records a failed upload for [targetKey] so out-of-range devices back off
  /// (`2m -> 5m -> 15m`) instead of hammering BLE connects on every trigger.
  Future<void> recordFailed(
    String id,
    String targetKey,
    int nowMs, {
    int? expectedRevision,
  }) => _mutate({
    'op': 'recordFailedDirect',
    'id': id,
    'target_key': targetKey,
    'expected_revision': ?expectedRevision,
  });

  /// Marks [targetKeys] as having queued updates waiting for cooldown expiry.
  Future<void> markPending(String id, Iterable<String> targetKeys) => _mutate({
    'op': 'markPending',
    'id': id,
    'target_keys': targetKeys.toList(growable: false),
  });

  /// Removes [targetKey] from pendingTargets (e.g., when skipped as unchanged).
  Future<void> clearPending(
    String id,
    String targetKey, {
    int? expectedRevision,
    int? expectedSourceSeq,
  }) => _mutate({
    'op': 'clearPending',
    'id': id,
    'target_key': targetKey,
      'expected_revision': ?expectedRevision,
      'expected_source_seq': ?expectedSourceSeq,
    },
  );

  @override
  void dispose() {
    _lifecycle = _StoreDisposed(wasLoaded: isLoaded);
    super.dispose();
  }
}
