part of 'mirror_rules.dart';

/// Outcome of resolving Android's single typed bootstrap payload (`OD-145`).
enum MirrorBootstrapStatus { ready, unsupported, error }

@immutable
class MirrorBootstrapResult {
  const MirrorBootstrapResult.ready({
    required this.storePath,
    this.legacyRulesJson,
    this.legacyPolicyJson,
    this.legacyLayoutsJson,
  }) : status = MirrorBootstrapStatus.ready,
       errorMessage = null;

  const MirrorBootstrapResult.unsupported()
    : status = MirrorBootstrapStatus.unsupported,
      storePath = null,
      legacyRulesJson = null,
      legacyPolicyJson = null,
      legacyLayoutsJson = null,
      errorMessage = null;

  const MirrorBootstrapResult.error(this.errorMessage)
    : status = MirrorBootstrapStatus.error,
      storePath = null,
      legacyRulesJson = null,
      legacyPolicyJson = null,
      legacyLayoutsJson = null;

  final MirrorBootstrapStatus status;
  final String? storePath;
  final String? legacyRulesJson;
  final String? legacyPolicyJson;
  final String? legacyLayoutsJson;
  final String? errorMessage;
}

/// One identifier-only package change entry read from Android's durable
/// `MirrorDemandInbox` (`OD-146`). Contains zero notification text or images.
@immutable
class MirrorDemandInboxEntry {
  const MirrorDemandInboxEntry({
    required this.packageName,
    required this.changeKind,
    required this.eventNumber,
    this.captureVersion = 0,
    this.observedAtMs = 0,
  });

  final String packageName;
  final String changeKind;
  final int eventNumber;
  final int captureVersion;
  final int observedAtMs;

  Map<String, Object?> toRustEntryJson() => {
    'packageName': packageName,
    'changeKind': changeKind,
    'eventNumber': eventNumber,
  };

  static MirrorDemandInboxEntry? fromMap(Object? raw) {
    if (raw is! Map<Object?, Object?>) return null;
    final pkg = raw['packageName'];
    final ev = raw['eventNumber'];
    if (pkg is! String || pkg.isEmpty || ev is! num) return null;
    final kind = raw['changeKind'] as String? ?? 'updated';
    return MirrorDemandInboxEntry(
      packageName: pkg,
      changeKind: kind,
      eventNumber: ev.toInt(),
      captureVersion: (raw['captureVersion'] as num?)?.toInt() ?? 0,
      observedAtMs: (raw['observedAtMs'] as num?)?.toInt() ?? 0,
    );
  }
}

/// Snapshot of Android's durable native demand inbox (`OD-146`).
@immutable
class MirrorDemandInboxSnapshot {
  const MirrorDemandInboxSnapshot({
    required this.epoch,
    this.rescanRequired = false,
    this.rescanEventNumber = 0,
    this.entries = const [],
  });

  final String epoch;
  final bool rescanRequired;
  final int rescanEventNumber;
  final List<MirrorDemandInboxEntry> entries;

  bool get isEmpty => !rescanRequired && entries.isEmpty;

  static MirrorDemandInboxSnapshot? fromMap(Map<Object?, Object?>? raw) {
    if (raw == null) return null;
    final epoch = raw['epoch'];
    if (epoch is! String || epoch.isEmpty) return null;
    final rescanRequired = (raw['rescanRequired'] as bool?) ?? false;
    final rescanEventNumber = (raw['rescanEventNumber'] as num?)?.toInt() ?? 0;
    final rawEntries = raw['entries'];
    final entries = <MirrorDemandInboxEntry>[];
    if (rawEntries is List<Object?>) {
      for (final item in rawEntries) {
        final parsed = MirrorDemandInboxEntry.fromMap(item);
        if (parsed != null) entries.add(parsed);
      }
    }
    return MirrorDemandInboxSnapshot(
      epoch: epoch,
      rescanRequired: rescanRequired,
      rescanEventNumber: rescanEventNumber,
      entries: List.unmodifiable(entries),
    );
  }
}

/// Persistence adapter for [MirrorRuleStore].
abstract class MirrorRulePersistence {
  Future<String?> loadJson();
  Future<void> saveJson(String json);
  Future<String?> loadPolicyJson() async => null;
  Future<void> savePolicyJson(String json) async {}

  /// Optional atomic mutation hook for cross-engine/native owners (e.g.
  /// Android `SharedPreferences` synchronized in Kotlin). Returns the updated
  /// full rules JSON if handled natively, or `null` to fall back to the
  /// in-process serialized load-modify-save path.
  Future<String?> mutateNative(Map<String, Object?> op) async => null;

  /// Optional path to the single versioned Rust `mirror_state_v1.json` file
  /// (`OD-145`). When non-null, [MirrorRuleStore] delegates all transitions,
  /// claims, and wake-plan projection to Rust's single-writer store.
  Future<String?> getMirrorStatePath() async => null;

  /// Typed single-call bootstrap distinguishing unsupported hosts (e.g., tests
  /// and desktop), absent legacy keys, and channel read errors (`OD-145` #6).
  Future<MirrorBootstrapResult> loadBootstrap() async {
    final path = await getMirrorStatePath();
    if (path == null || path.isEmpty) {
      return const MirrorBootstrapResult.unsupported();
    }
    return MirrorBootstrapResult.ready(
      storePath: path,
      legacyRulesJson: await loadJson(),
      legacyPolicyJson: await loadPolicyJson(),
    );
  }

  /// Notifies the host OS scheduler to reconcile from the latest committed
  /// `mirror_state_v1.json` after a Rust commit succeeds.
  Future<void> reconcileMirrorSchedule(int stateGeneration) async {}

  /// Reads the current durable native demand inbox snapshot (`OD-146`), or
  /// returns `null` on platforms without a native notification inbox.
  Future<MirrorDemandInboxSnapshot?> readDemandInbox() async => null;

  /// Conditionally acknowledges imported demand inbox entries ONLY AFTER Rust
  /// has durably committed them (`OD-146`).
  Future<void> ackDemandInbox({
    required String epoch,
    required Map<String, int> ackedEntries,
    required int ackedRescanEventNumber,
  }) async {}
}

class MethodChannelMirrorRulePersistence implements MirrorRulePersistence {
  MethodChannelMirrorRulePersistence({
    MethodChannel? channel,
    bool? requireNativeBootstrap,
  }) : _channel =
           channel ??
           const MethodChannel('org.opendisplay.studio/device_store'),
       requireNativeBootstrap =
           requireNativeBootstrap ??
           (!kIsWeb && defaultTargetPlatform == TargetPlatform.android);

  final MethodChannel _channel;

  /// When `true` (Android production), a missing `loadMirrorBootstrap` handler
  /// fails closed as a retryable error rather than activating legacy fallback
  /// (`OD-145` #6).
  final bool requireNativeBootstrap;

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

  @override
  Future<String?> loadPolicyJson() async {
    try {
      return await _channel.invokeMethod<String>('loadMirrorPolicy');
    } on MissingPluginException {
      return null;
    } on PlatformException {
      return null;
    }
  }

  @override
  Future<void> savePolicyJson(String json) async {
    try {
      await _channel.invokeMethod<bool>('saveMirrorPolicy', {'json': json});
    } on MissingPluginException {
      // Non-Android / unit test host.
    } on PlatformException {
      // Best-effort persistence.
    }
  }

  @override
  Future<String?> mutateNative(Map<String, Object?> op) async {
    try {
      return await _channel.invokeMethod<String>('mutateMirrorRule', op);
    } on MissingPluginException {
      return null;
    } on PlatformException {
      return null;
    }
  }

  @override
  Future<String?> getMirrorStatePath() async {
    try {
      return await _channel.invokeMethod<String>('getMirrorStatePath');
    } on MissingPluginException {
      return null;
    } on PlatformException {
      return null;
    }
  }

  @override
  Future<MirrorBootstrapResult> loadBootstrap() async {
    try {
      final raw = await _channel.invokeMethod<Map<Object?, Object?>>(
        'loadMirrorBootstrap',
      );
      if (raw == null) {
        return const MirrorBootstrapResult.error(
          'Android bootstrap returned null payload',
        );
      }
      final storePath = raw['storePath'];
      if (storePath is! String || storePath.isEmpty) {
        return const MirrorBootstrapResult.error(
          'Android bootstrap missing storePath',
        );
      }
      final legacyRules = raw['legacyRulesJson'];
      final legacyPolicy = raw['legacyPolicyJson'];
      final legacyLayouts = raw['legacyLayoutsJson'];
      if ((legacyRules != null && legacyRules is! String) ||
          (legacyPolicy != null && legacyPolicy is! String) ||
          (legacyLayouts != null && legacyLayouts is! String)) {
        return const MirrorBootstrapResult.error(
          'Android bootstrap returned non-string legacy field',
        );
      }
      return MirrorBootstrapResult.ready(
        storePath: storePath,
        legacyRulesJson: legacyRules as String?,
        legacyPolicyJson: legacyPolicy as String?,
        legacyLayoutsJson: legacyLayouts as String?,
      );
    } on MissingPluginException {
      if (requireNativeBootstrap) {
        return const MirrorBootstrapResult.error(
          'Missing Android loadMirrorBootstrap handler',
        );
      }
      return const MirrorBootstrapResult.unsupported();
    } on PlatformException catch (err) {
      return MirrorBootstrapResult.error(
        'bootstrap PlatformException(${err.code}): ${err.message}',
      );
    } catch (err) {
      return MirrorBootstrapResult.error('bootstrap error: $err');
    }
  }

  @override
  Future<void> reconcileMirrorSchedule(int stateGeneration) async {
    try {
      await _channel.invokeMethod<bool>('reconcileMirrorSchedule', {
        'stateGeneration': stateGeneration,
      });
    } on MissingPluginException {
      // Non-Android / unit test host.
    } on PlatformException {
      // Best-effort reconciliation.
    }
  }

  @override
  Future<MirrorDemandInboxSnapshot?> readDemandInbox() async {
    try {
      final raw = await _channel.invokeMethod<Map<Object?, Object?>>(
        'readMirrorDemandInbox',
      );
      return MirrorDemandInboxSnapshot.fromMap(raw);
    } on MissingPluginException {
      return null;
    } on PlatformException {
      return null;
    }
  }

  @override
  Future<void> ackDemandInbox({
    required String epoch,
    required Map<String, int> ackedEntries,
    required int ackedRescanEventNumber,
  }) async {
    try {
      await _channel.invokeMethod<bool>('ackMirrorDemandInbox', {
        'epoch': epoch,
        'ackedEntries': ackedEntries,
        'ackedRescanEventNumber': ackedRescanEventNumber,
      });
    } on MissingPluginException {
      // Non-Android / unit test host.
    } on PlatformException {
      // Unacked entries stay durable and will be idempotently re-imported.
    }
  }
}

/// Active Rust-authorized delivery claim returned by `OD-145` `claimAttempt`.
@immutable
class MirrorAttemptClaim {
  const MirrorAttemptClaim({
    required this.attemptId,
    required this.ruleId,
    required this.targetKey,
    required this.ruleRevision,
    required this.policyGeneration,
    required this.boardGeneration,
    required this.sourceSeq,
    required this.checkpointVersion,
    this.heartbeatDue = false,
    this.nextHeartbeatAtMs,
    this.boardJson,
  });

  final int attemptId;
  final String ruleId;
  final String targetKey;
  final int ruleRevision;
  final int policyGeneration;
  final int boardGeneration;
  final int sourceSeq;
  final int checkpointVersion;
  final bool heartbeatDue;
  final int? nextHeartbeatAtMs;
  final Map<String, Object?>? boardJson;

  factory MirrorAttemptClaim.fromJson(Map<String, Object?> json) {
    final rawBoard = json['boardJson'];
    return MirrorAttemptClaim(
      attemptId: (json['attemptId'] as num).toInt(),
      ruleId: json['ruleId'] as String,
      targetKey: json['targetKey'] as String,
      ruleRevision: (json['ruleRevision'] as num).toInt(),
      policyGeneration: (json['policyGeneration'] as num).toInt(),
      boardGeneration: (json['boardGeneration'] as num).toInt(),
      sourceSeq: (json['sourceSeq'] as num).toInt(),
      checkpointVersion: (json['checkpointVersion'] as num).toInt(),
      heartbeatDue: (json['heartbeatDue'] as bool?) ?? false,
      nextHeartbeatAtMs: (json['nextHeartbeatAtMs'] as num?)?.toInt(),
      boardJson: rawBoard is Map<String, Object?> ? rawBoard : null,
    );
  }
}

/// Typed result of attempting an automatic or manual Rust delivery claim.
@immutable
class MirrorClaimOutcome {
  const MirrorClaimOutcome({
    this.claim,
    this.deferredUntilMs,
    this.rejectionReason,
  });

  final MirrorAttemptClaim? claim;
  final int? deferredUntilMs;
  final String? rejectionReason;
}
