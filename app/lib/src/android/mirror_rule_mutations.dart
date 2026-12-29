part of 'mirror_rules.dart';

extension _MirrorRuleStoreMutations on MirrorRuleStore {
  Future<void> _mutate(Map<String, Object?> rustOp) =>
      _withPersistenceLock(() async {
        if (_isPermanentlyFailedClosed) return;
        if (await _ensureRustReady()) {
          await _runRustOp(rustOp);
        }
      });

  Future<void> _savePolicyImpl(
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

  Future<void> _saveBoardImpl(
    String boardId,
    Map<String, Object?> boardJson, {
    int? expectedBoardGeneration,
  }) => _mutate({
    'op': 'saveBoard',
    'board_id': boardId,
    'board_json': boardJson,
    'expected_board_generation': ?expectedBoardGeneration,
  });

  Future<void> _removeBoardImpl(
    String boardId, {
    int? expectedBoardGeneration,
  }) => _mutate({
    'op': 'removeBoard',
    'board_id': boardId,
    'expected_board_generation': ?expectedBoardGeneration,
  });

  Future<void> _updateBoardMetadataImpl(
    String boardId,
    List<String> notificationPackages, {
    int? expectedBoardGeneration,
  }) => _mutate({
    'op': 'updateBoardMetadata',
    'board_id': boardId,
    'notification_packages': notificationPackages,
    'expected_board_generation': ?expectedBoardGeneration,
  });

  Future<void> _recordPackageEventImpl(String packageName) =>
      _mutate({'op': 'recordPackageEvent', 'package_name': packageName});

  Future<int> _importNativeDemandInboxImpl() => _withPersistenceLock(() async {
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

  Future<MirrorClaimOutcome> _claimAttemptImpl(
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

  Future<bool> _validateClaimImpl(int attemptId) async {
    if (!usesRustEngine || !RustLib.instance.initialized) return false;
    try {
      await _runRustOp({'op': 'validateClaim', 'attempt_id': attemptId});
      return true;
    } catch (_) {
      return false;
    }
  }

  Future<bool> _completeClaimSentImpl(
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

  Future<bool> _completeClaimUnchangedImpl(int attemptId) async {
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

  Future<void> _completeClaimFailedImpl(int attemptId) async {
    if (!usesRustEngine || !RustLib.instance.initialized) return;
    try {
      await _runRustOp({'op': 'completeClaimFailed', 'attempt_id': attemptId});
    } catch (_) {}
  }

  Future<void> _completeClaimDeferredImpl(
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

  Future<void> _releaseClaimImpl(int attemptId) async {
    if (!usesRustEngine || !RustLib.instance.initialized) return;
    try {
      await _runRustOp({'op': 'releaseClaim', 'attempt_id': attemptId});
    } catch (_) {}
  }

  Future<void> _upsertImpl(MirrorRule rule) => _mutate({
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

  Future<void> _removeImpl(String id, {int? expectedRevision}) => _mutate({
    'op': 'removeRule',
    'id': id,
    'expected_revision': ?(expectedRevision ?? _rules[id]?.revision),
  });

  Future<void> _setEnabledImpl(
    String id,
    bool enabled, {
    int? expectedRevision,
  }) => _mutate({
    'op': 'setRuleEnabled',
    'id': id,
    'enabled': enabled,
    'expected_revision': ?(expectedRevision ?? _rules[id]?.revision),
  });

  Future<void> _recordSentImpl(
    String id,
    String targetKey, {
    String? contentKey,
    bool usedFullRefresh = true,
    int? expectedRevision,
  }) => _mutate({
    'op': 'recordSentDirect',
    'id': id,
    'target_key': targetKey,
    'content_key': ?contentKey,
    'used_full_refresh': usedFullRefresh,
    'expected_revision': ?expectedRevision,
  });

  Future<void> _recordFailedImpl(
    String id,
    String targetKey, {
    int? expectedRevision,
  }) => _mutate({
    'op': 'recordFailedDirect',
    'id': id,
    'target_key': targetKey,
    'expected_revision': ?expectedRevision,
  });

  Future<void> _markPendingImpl(String id, Iterable<String> targetKeys) =>
      _mutate({
        'op': 'markPending',
        'id': id,
        'target_keys': targetKeys.toList(growable: false),
      });

  Future<void> _clearPendingImpl(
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
  });
}
