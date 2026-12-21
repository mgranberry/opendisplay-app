import 'dart:async';

import '../rust/ble.dart' as frb_ble;
import 'device_registry_models.dart';
import 'remembered_device_store.dart';

/// Single source of truth for remembered tag membership, user preferences,
/// verified aliases, cached display profiles, and bounded transient discovery
/// observations (`OD-148`).
///
/// Key invariants:
/// - Remembered membership and preferences live in [_snapshot] and are mutated
///   exclusively via key-scoped [RegistryCommand]s committed with optimistic
///   concurrency control (revision-checked CAS) against [_store].
/// - Transient discovery observations live in [_observations], are bounded by
///   TTL and capacity, and NEVER trigger durable writes.
/// - Late callbacks from prior scan generations are dropped.
/// - Forgotten tags cannot be revived by delayed probe metadata, and re-adding
///   a forgotten tag allocates a strictly higher [RememberedTarget.membershipGeneration]
///   that rejects probes captured before the forget.
/// - Corrupted or unsupported-schema storage preserves original bytes and blocks
///   writes instead of overwriting with an empty snapshot.
class DeviceRegistry {
  DeviceRegistry({
    required DeviceRegistryStore store,
    DateTime Function()? clock,
    this.observationTtl = const Duration(minutes: 5),
    this.maxTransientObservations = 128,
    this.readOnlyMembership = false,
    this.onChanged,
  }) : _store = store,
       _clock = clock ?? DateTime.now,
       _status = store.isSessionOnly
           ? DeviceStoreStatus.sessionOnly
           : DeviceStoreStatus.absent;

  static const int _maxCasRetries = 8;

  final DeviceRegistryStore _store;
  final DateTime Function() _clock;
  final Duration observationTtl;
  final int maxTransientObservations;

  /// When `true` (e.g. headless background worker), membership-mutating commands
  /// are rejected while key-scoped probe metadata updates remain allowed.
  final bool readOnlyMembership;

  /// Optional callback invoked after committed state or observation changes.
  final void Function()? onChanged;

  DeviceRegistrySnapshot _snapshot = DeviceRegistrySnapshot.empty;
  DeviceStoreStatus _status;
  RegistryError? _lastError;
  bool _loaded = false;
  Future<void>? _loadFuture;
  int? _loadFutureEpoch;
  Future<void> _mutationChain = Future<void>.value();
  int _localMutationEpoch = 0;

  // Ephemeral observations separated from remembered membership.
  final Map<String, DiscoveryObservation> _observations = {};
  BigInt? _activeBleScanGen;
  final Set<String> _heardInCurrentBleScan = {};
  int _activeLanDiscoveryGen = 0;
  final Set<String> _heardInLanDiscovery = {};

  DeviceRegistrySnapshot get snapshot => _snapshot;
  int get revision => _snapshot.revision;
  int get nextMembershipGeneration => _snapshot.nextMembershipGeneration;
  DeviceStoreStatus get status => _status;
  RegistryError? get lastError => _lastError;
  bool get isLoaded => _loaded;

  RegistryStorageMode get storageMode {
    if (_status == DeviceStoreStatus.corrupted ||
        _status == DeviceStoreStatus.unsupportedSchema) {
      return RegistryStorageMode.repairRequired;
    }
    if (_status == DeviceStoreStatus.sessionOnly || _store.isSessionOnly) {
      return RegistryStorageMode.sessionOnly;
    }
    return RegistryStorageMode.durable;
  }

  /// Single-flight initial load. Concurrent callers share the same in-flight future.
  Future<void> load() {
    if (_loaded) {
      return _loadFuture ?? Future<void>.value();
    }
    if (_loadFuture != null && _loadFutureEpoch == _localMutationEpoch) {
      return _loadFuture!;
    }
    final epoch = _localMutationEpoch;
    late final Future<void> future;
    future = _loadImpl(force: false).whenComplete(() {
      if (identical(_loadFuture, future)) {
        _loadFuture = null;
        _loadFutureEpoch = null;
      }
    });
    _loadFuture = future;
    _loadFutureEpoch = epoch;
    return future;
  }

  /// Reloads the latest durable snapshot from the store (e.g. on resume or
  /// after another engine committed a newer revision).
  Future<void> reload() {
    if (_loadFuture != null && _loadFutureEpoch == _localMutationEpoch) {
      return _loadFuture!;
    }
    final epoch = _localMutationEpoch;
    late final Future<void> future;
    future = _loadImpl(force: true).whenComplete(() {
      if (identical(_loadFuture, future)) {
        _loadFuture = null;
        _loadFutureEpoch = null;
      }
    });
    _loadFuture = future;
    _loadFutureEpoch = epoch;
    return future;
  }

  Future<void> _loadImpl({required bool force}) async {
    if (_loaded && !force) return;
    final startEpoch = _localMutationEpoch;
    final res = await _store.load();
    // Discard stale load/reload responses if a local CAS mutation committed
    // while `_store.load()` was in flight (`S1`).
    if (_localMutationEpoch != startEpoch) {
      return;
    }
    _applyStoreLoadResult(res);
    _loaded = true;
    onChanged?.call();
  }

  void _applyStoreLoadResult(DeviceStoreLoadResult res) {
    switch (res.status) {
      case DeviceStoreStatus.absent:
        _status = _store.isSessionOnly
            ? DeviceStoreStatus.sessionOnly
            : DeviceStoreStatus.absent;
        _snapshot = DeviceRegistrySnapshot.empty;
        _lastError = null;
      case DeviceStoreStatus.sessionOnly:
        _status = DeviceStoreStatus.sessionOnly;
        if (res.rawJson != null && res.rawJson!.isNotEmpty) {
          final decoded = DeviceRegistryCodec.decode(res.rawJson);
          if (decoded.isValid && decoded.snapshot != null) {
            _snapshot = decoded.snapshot!;
            _lastError = null;
          } else {
            _status = decoded.status;
            _lastError = RegistryError(
              code: decoded.status == DeviceStoreStatus.unsupportedSchema
                  ? RegistryErrorCode.unsupportedSchema
                  : RegistryErrorCode.corruptedData,
              message: decoded.errorMessage ?? 'Invalid session store payload',
            );
          }
        } else {
          _snapshot = DeviceRegistrySnapshot.empty;
          _lastError = null;
        }
      case DeviceStoreStatus.ok:
        final decoded = DeviceRegistryCodec.decode(res.rawJson);
        if (decoded.isValid && decoded.snapshot != null) {
          _status = DeviceStoreStatus.ok;
          _snapshot = decoded.snapshot!;
          _lastError = null;
        } else {
          _status = decoded.status;
          _lastError = RegistryError(
            code: decoded.status == DeviceStoreStatus.unsupportedSchema
                ? RegistryErrorCode.unsupportedSchema
                : RegistryErrorCode.corruptedData,
            message: decoded.errorMessage ?? 'Corrupted device registry payload',
          );
        }
      case DeviceStoreStatus.corrupted:
        _status = DeviceStoreStatus.corrupted;
        _lastError = RegistryError(
          code: RegistryErrorCode.corruptedData,
          message: res.errorMessage ?? 'Corrupted device registry payload',
        );
      case DeviceStoreStatus.unsupportedSchema:
        _status = DeviceStoreStatus.unsupportedSchema;
        _lastError = RegistryError(
          code: RegistryErrorCode.unsupportedSchema,
          message: res.errorMessage ?? 'Unsupported device registry schema',
        );
      case DeviceStoreStatus.denied:
        _status = DeviceStoreStatus.denied;
        _lastError = RegistryError(
          code: RegistryErrorCode.storageDenied,
          message: res.errorMessage ?? 'Storage access denied',
          retryable: true,
        );
      case DeviceStoreStatus.ioError:
        _status = DeviceStoreStatus.ioError;
        _lastError = RegistryError(
          code: RegistryErrorCode.ioFailure,
          message: res.errorMessage ?? 'Failed to load device registry',
          retryable: true,
        );
    }
  }

  // ---------------------------------------------------------------------------
  // Discovery Observations (ephemeral, bounded, zero durable writes)
  // ---------------------------------------------------------------------------

  void beginBleScan(BigInt scanGeneration) {
    _activeBleScanGen = scanGeneration;
    _heardInCurrentBleScan.clear();
    pruneExpiredObservations();
    onChanged?.call();
  }

  void endBleScan([BigInt? scanGeneration]) {
    if (scanGeneration == null || _activeBleScanGen == scanGeneration) {
      _activeBleScanGen = null;
    }
  }

  /// Records a BLE advertisement observation if [scanGeneration] matches the
  /// active scan. Returns `false` if dropped as stale. Never writes to storage.
  bool recordBleObservation({
    required BigInt scanGeneration,
    required String deviceKey,
    String? localName,
    int? rssi,
    bool hasMsd = false,
    int? batteryMv,
    int? temperatureC,
    String? hardwareId,
  }) {
    if (_activeBleScanGen == null || _activeBleScanGen != scanGeneration) {
      return false;
    }
    final now = _clock();
    pruneExpiredObservations(now: now);
    final prev = _observations[deviceKey];
    _observations[deviceKey] = DiscoveryObservation(
      deviceKey: deviceKey,
      source: RegistryRouteKind.ble,
      observedAt: now,
      expiresAt: now.add(observationTtl),
      scanGeneration: scanGeneration,
      localName: (localName != null && localName.isNotEmpty)
          ? localName
          : prev?.localName,
      rssi: rssi ?? prev?.rssi,
      hasMsd: hasMsd || (prev?.hasMsd ?? false),
      batteryMv: batteryMv ?? prev?.batteryMv,
      temperatureC: temperatureC ?? prev?.temperatureC,
      lanEndpoint: prev?.lanEndpoint,
      hardwareId: hardwareId ?? prev?.hardwareId,
    );
    _heardInCurrentBleScan.add(deviceKey);
    _enforceObservationCapacity();
    onChanged?.call();
    return true;
  }

  /// Starts a new LAN discovery pass and returns its generation token.
  int beginLanDiscovery() {
    _activeLanDiscoveryGen += 1;
    _heardInLanDiscovery.clear();
    pruneExpiredObservations();
    return _activeLanDiscoveryGen;
  }

  /// Records a LAN mDNS discovery observation if [lanGeneration] is current.
  /// Returns `false` if dropped as stale. Never writes to storage.
  bool recordLanObservation({
    required int lanGeneration,
    required String deviceKey,
    required LanEndpoint endpoint,
    String? localName,
    String? hardwareId,
  }) {
    if (lanGeneration != _activeLanDiscoveryGen) {
      return false;
    }
    final now = _clock();
    pruneExpiredObservations(now: now);
    final prev = _observations[deviceKey];
    _observations[deviceKey] = DiscoveryObservation(
      deviceKey: deviceKey,
      source: RegistryRouteKind.lan,
      observedAt: now,
      expiresAt: now.add(observationTtl),
      localName: (localName != null && localName.isNotEmpty)
          ? localName
          : (prev?.localName ?? '${endpoint.host}:${endpoint.port}'),
      lanEndpoint: endpoint,
      hardwareId: hardwareId ?? prev?.hardwareId,
    );
    _heardInLanDiscovery.add(deviceKey);
    _enforceObservationCapacity();
    onChanged?.call();
    return true;
  }

  /// Removes expired observations according to [_clock].
  int pruneExpiredObservations({DateTime? now}) {
    final ts = now ?? _clock();
    final expired = <String>[];
    _observations.forEach((key, obs) {
      if (obs.isExpiredAt(ts)) {
        expired.add(key);
      }
    });
    for (final key in expired) {
      _observations.remove(key);
      _heardInCurrentBleScan.remove(key);
      _heardInLanDiscovery.remove(key);
    }
    return expired.length;
  }

  void _enforceObservationCapacity() {
    if (_observations.length <= maxTransientObservations) return;
    // Evict oldest transient (non-remembered) observations first.
    final candidates = _observations.values
        .where((o) => findRememberedTarget(o.deviceKey) == null)
        .toList()
      ..sort((a, b) => a.observedAt.compareTo(b.observedAt));
    var toDrop = _observations.length - maxTransientObservations;
    for (final obs in candidates) {
      if (toDrop <= 0) break;
      _observations.remove(obs.deviceKey);
      _heardInCurrentBleScan.remove(obs.deviceKey);
      _heardInLanDiscovery.remove(obs.deviceKey);
      toDrop -= 1;
    }
  }

  DiscoveryObservation? activeObservationFor(String key) {
    final obs = _observations[key];
    if (obs == null) return null;
    if (obs.isExpiredAt(_clock())) {
      _observations.remove(key);
      _heardInCurrentBleScan.remove(key);
      _heardInLanDiscovery.remove(key);
      return null;
    }
    return obs;
  }

  // ---------------------------------------------------------------------------
  // Read-only Views & Projections
  // ---------------------------------------------------------------------------

  RememberedTarget? findRememberedTarget(String keyOrTargetId) {
    final matches = _findRememberedMatches(_snapshot.targets, keyOrTargetId);
    if (matches.length == 1) return matches.first;
    return null;
  }

  static List<RememberedTarget> _findRememberedMatches(
    List<RememberedTarget> targets,
    String keyOrTargetId,
  ) {
    final matches = <RememberedTarget>[];
    for (final t in targets) {
      if (t.matchesKey(keyOrTargetId)) {
        matches.add(t);
      }
    }
    return matches;
  }

  bool isRemembered(String key) => findRememberedTarget(key) != null;
  bool isClaimed(String key) => findRememberedTarget(key)?.claimed ?? false;
  bool isIgnored(String key) => findRememberedTarget(key)?.ignored ?? false;
  String? userLabelFor(String key) => findRememberedTarget(key)?.userLabel;
  int membershipGenerationFor(String key) =>
      findRememberedTarget(key)?.membershipGeneration ?? 0;

  bool isHeard(String key) {
    final now = _clock();
    bool keyHeard(String k) {
      final obs = _observations[k];
      if (obs == null || obs.isExpiredAt(now)) return false;
      return _heardInCurrentBleScan.contains(k) ||
          _heardInLanDiscovery.contains(k);
    }

    if (keyHeard(key)) return true;
    final target = findRememberedTarget(key);
    if (target == null) return false;
    if (keyHeard(target.legacyDeviceKey)) return true;
    for (final alias in target.verifiedAliases) {
      if (keyHeard(alias)) return true;
    }
    for (final route in target.verifiedRoutes) {
      if (keyHeard(route.address)) return true;
    }
    return false;
  }

  LanEndpoint? lanEndpointFor(String key) {
    final target = findRememberedTarget(key);
    if (target != null) {
      if (target.manualLanEndpoint != null) return target.manualLanEndpoint;
      for (final route in target.verifiedRoutes) {
        if (route.lanEndpoint != null) return route.lanEndpoint;
      }
      final obs = activeObservationFor(target.legacyDeviceKey);
      if (obs?.lanEndpoint != null) return obs!.lanEndpoint;
      for (final alias in target.verifiedAliases) {
        final aliasObs = activeObservationFor(alias);
        if (aliasObs?.lanEndpoint != null) return aliasObs!.lanEndpoint;
      }
    }
    return activeObservationFor(key)?.lanEndpoint;
  }

  bool isLanDevice(String key) => lanEndpointFor(key) != null;

  frb_ble.BleProbedTagConfig? cachedConfigFor(String key) =>
      findRememberedTarget(key)?.cachedConfig;

  /// Projects remembered targets + active transient observations into a
  /// read-only list of [frb_ble.BleDiscoveredTag]s assembled by stable identity.
  List<frb_ble.BleDiscoveredTag> get projectedTags {
    final now = _clock();
    pruneExpiredObservations(now: now);

    final out = <frb_ble.BleDiscoveredTag>[];
    final coveredObsKeys = <String>{};

    for (final t in _snapshot.targets) {
      DiscoveryObservation? bestObs;
      void consider(String k) {
        coveredObsKeys.add(k);
        final obs = _observations[k];
        if (obs != null && !obs.isExpiredAt(now)) {
          if (bestObs == null || obs.observedAt.isAfter(bestObs!.observedAt)) {
            bestObs = obs;
          }
        }
      }

      consider(t.targetId);
      consider(t.legacyDeviceKey);
      for (final a in t.verifiedAliases) {
        consider(a);
      }
      for (final r in t.verifiedRoutes) {
        consider(r.address);
      }

      final heard = isHeard(t.legacyDeviceKey);
      out.add(
        frb_ble.BleDiscoveredTag(
          deviceKey: t.legacyDeviceKey,
          scanGeneration: bestObs?.scanGeneration ?? BigInt.zero,
          localName: t.effectiveName ?? bestObs?.localName,
          rssi: heard ? bestObs?.rssi : null,
          hasMsd: bestObs?.hasMsd ?? t.hasMsd,
          batteryMv: bestObs?.batteryMv ?? t.batteryMv,
          temperatureC: bestObs?.temperatureC ?? t.temperatureC,
        ),
      );
    }

    for (final obs in _observations.values) {
      if (coveredObsKeys.contains(obs.deviceKey)) continue;
      if (obs.isExpiredAt(now)) continue;
      out.add(obs.toDiscoveredTag());
    }

    return List.unmodifiable(out);
  }

  /// Unignored tags with claimed targets sorted first (preserving existing order).
  List<frb_ble.BleDiscoveredTag> get visibleTags {
    final visible = projectedTags
        .where((tag) => !isIgnored(tag.deviceKey))
        .toList();
    visible.sort((a, b) {
      final aClaimed = isClaimed(a.deviceKey) ? 0 : 1;
      final bClaimed = isClaimed(b.deviceKey) ? 0 : 1;
      return aClaimed.compareTo(bClaimed);
    });
    return List.unmodifiable(visible);
  }

  List<frb_ble.BleDiscoveredTag> get ignoredTags => List.unmodifiable(
    projectedTags.where((tag) => isIgnored(tag.deviceKey)),
  );

  /// Finds a projected tag by `targetId`, `legacyDeviceKey`, or verified alias.
  /// Works even when the target is remembered and offline with zero live routes.
  frb_ble.BleDiscoveredTag? findProjectedTag(String keyOrTargetId) {
    final target = findRememberedTarget(keyOrTargetId);
    final lookupKey = target?.legacyDeviceKey ?? keyOrTargetId;
    for (final tag in projectedTags) {
      if (tag.deviceKey == lookupKey) return tag;
    }
    return null;
  }

  /// Exports stable canonical identity, membership/profile revisions, and
  /// route candidates for OD-149 transport admission and saved mirror rules.
  ///
  /// Never falls back to an unrelated device on missing, ambiguous, or
  /// conflicted identity.
  TargetResolution resolveTarget(String keyOrTargetId) {
    final now = _clock();
    pruneExpiredObservations(now: now);

    final matches = _findRememberedMatches(_snapshot.targets, keyOrTargetId);
    if (matches.length > 1) {
      return TargetResolution(
        status: TargetResolutionStatus.ambiguous,
        requestedKey: keyOrTargetId,
        conflictReason: 'Multiple remembered targets match "$keyOrTargetId"',
      );
    }
    if (matches.length == 1) {
      final t = matches.first;
      if (t.identityConflict) {
        return TargetResolution(
          status: TargetResolutionStatus.conflicted,
          requestedKey: keyOrTargetId,
          targetId: t.targetId,
          membershipGeneration: t.membershipGeneration,
          profileRevision: t.profileRevision,
          bindingRevision: t.bindingRevision,
          hardwareId: t.hardwareId,
          cachedConfig: t.cachedConfig,
          conflictReason:
              t.conflictReason ?? 'Unresolved identity/preference conflict',
        );
      }

      final routes = <RouteCandidate>[];
      final seenAddresses = <String>{};

      for (final vr in t.verifiedRoutes) {
        final obs = _observations[vr.address];
        final active = obs != null && !obs.isExpiredAt(now);
        seenAddresses.add('${vr.kind.name}:${vr.address}');
        routes.add(
          RouteCandidate(
            kind: vr.kind,
            address: vr.address,
            verified: true,
            reachable: active,
            lanEndpoint: vr.lanEndpoint ?? obs?.lanEndpoint,
            lastSeenAt: active ? obs.observedAt : null,
          ),
        );
      }

      void addObservedIfPresent(String k) {
        final obs = _observations[k];
        if (obs == null || obs.isExpiredAt(now)) return;
        final sig = '${obs.source.name}:${obs.deviceKey}';
        if (seenAddresses.contains(sig)) return;
        seenAddresses.add(sig);
        routes.add(
          RouteCandidate(
            kind: obs.source,
            address: obs.deviceKey,
            verified: t.hardwareId != null && obs.hardwareId == t.hardwareId,
            reachable: true,
            lanEndpoint: obs.lanEndpoint,
            lastSeenAt: obs.observedAt,
          ),
        );
      }

      addObservedIfPresent(t.legacyDeviceKey);
      for (final alias in t.verifiedAliases) {
        addObservedIfPresent(alias);
      }

      if (t.manualLanEndpoint != null) {
        final manualAddr = 'lan:${t.manualLanEndpoint!.host}:${t.manualLanEndpoint!.port}';
        final sig = '${RegistryRouteKind.manualLan.name}:$manualAddr';
        if (!seenAddresses.contains(sig)) {
          seenAddresses.add(sig);
          routes.add(
            RouteCandidate(
              kind: RegistryRouteKind.manualLan,
              address: manualAddr,
              verified: false,
              reachable: false,
              lanEndpoint: t.manualLanEndpoint,
            ),
          );
        }
      }

      return TargetResolution(
        status: TargetResolutionStatus.resolved,
        requestedKey: keyOrTargetId,
        targetId: t.targetId,
        membershipGeneration: t.membershipGeneration,
        profileRevision: t.profileRevision,
        bindingRevision: t.bindingRevision,
        hardwareId: t.hardwareId,
        routes: List.unmodifiable(routes),
        cachedConfig: t.cachedConfig,
      );
    }

    final obs = activeObservationFor(keyOrTargetId);
    if (obs != null) {
      return TargetResolution(
        status: TargetResolutionStatus.transientOnly,
        requestedKey: keyOrTargetId,
        targetId: obs.deviceKey,
        routes: List.unmodifiable([
          RouteCandidate(
            kind: obs.source,
            address: obs.deviceKey,
            verified: false,
            reachable: true,
            lanEndpoint: obs.lanEndpoint,
            lastSeenAt: obs.observedAt,
          ),
        ]),
      );
    }

    return TargetResolution(
      status: TargetResolutionStatus.missing,
      requestedKey: keyOrTargetId,
    );
  }

  // ---------------------------------------------------------------------------
  // Serialized Command Execution with CAS Retry
  // ---------------------------------------------------------------------------

  Future<RegistryMutationResult> execute(RegistryCommand command) {
    final completer = Completer<RegistryMutationResult>();
    _mutationChain = _mutationChain.then((_) async {
      try {
        final result = await _executeSerialized(command);
        completer.complete(result);
      } catch (err, st) {
        completer.completeError(err, st);
      }
    });
    return completer.future;
  }

  Future<RegistryMutationResult> _executeSerialized(
    RegistryCommand command,
  ) async {
    // Ensure initial load finishes before any mutation.
    if (!_loaded) {
      await load();
    }

    if (readOnlyMembership &&
        command is! ApplyProbeMetadataCommand &&
        command is! RecordVerifiedAliasCommand) {
      const err = RegistryError(
        code: RegistryErrorCode.readOnly,
        message: 'Membership mutations are disabled on this read-only client',
      );
      _lastError = err;
      return RegistryMutationResult(
        committed: false,
        revision: _snapshot.revision,
        error: err,
      );
    }

    if (_status == DeviceStoreStatus.corrupted ||
        _status == DeviceStoreStatus.unsupportedSchema) {
      final err = RegistryError(
        code: _status == DeviceStoreStatus.unsupportedSchema
            ? RegistryErrorCode.unsupportedSchema
            : RegistryErrorCode.corruptedData,
        message:
            _lastError?.message ??
            'Cannot mutate registry while stored data requires repair',
      );
      _lastError = err;
      return RegistryMutationResult(
        committed: false,
        revision: _snapshot.revision,
        error: err,
      );
    }

    for (var attempt = 0; attempt < _maxCasRetries; attempt++) {
      final current = _snapshot;
      final applied = _applyCommand(current, command);
      if (applied.error != null) {
        _lastError = applied.error;
        return RegistryMutationResult(
          committed: false,
          revision: current.revision,
          targetId: applied.targetId,
          error: applied.error,
        );
      }
      if (applied.rejectedReason != null || applied.next == null) {
        return RegistryMutationResult(
          committed: false,
          revision: current.revision,
          targetId: applied.targetId,
          membershipGeneration: applied.membershipGeneration,
          profileRevision: applied.profileRevision,
          rejectedReason: applied.rejectedReason,
        );
      }

      final nextSnapshot = DeviceRegistrySnapshot(
        schemaVersion: DeviceRegistryCodec.currentSchemaVersion,
        revision: current.revision + 1,
        nextMembershipGeneration: applied.next!.nextMembershipGeneration,
        targets: applied.next!.targets,
        extraRootFields: applied.next!.extraRootFields,
      );
      final encoded = DeviceRegistryCodec.encode(nextSnapshot);

      final commitRes = await _store.commit(
        expectedRevision: current.revision,
        nextRevision: nextSnapshot.revision,
        json: encoded,
      );

      if (commitRes.committed) {
        _localMutationEpoch += 1;
        _snapshot = nextSnapshot;
        _status = commitRes.status == DeviceStoreStatus.sessionOnly
            ? DeviceStoreStatus.sessionOnly
            : DeviceStoreStatus.ok;
        _lastError = null;
        onChanged?.call();
        return RegistryMutationResult(
          committed: true,
          revision: _snapshot.revision,
          targetId: applied.targetId,
          membershipGeneration: applied.membershipGeneration,
          profileRevision: applied.profileRevision,
        );
      }

      if (commitRes.conflict) {
        // Reload the latest durable state and re-apply the key-scoped command!
        if (commitRes.currentJson != null && commitRes.currentJson!.isNotEmpty) {
          final decoded = DeviceRegistryCodec.decode(commitRes.currentJson);
          if (decoded.isValid && decoded.snapshot != null) {
            _localMutationEpoch += 1;
            _snapshot = decoded.snapshot!;
            _status = _store.isSessionOnly
                ? DeviceStoreStatus.sessionOnly
                : DeviceStoreStatus.ok;
            continue;
          } else {
            _localMutationEpoch += 1;
            _status = decoded.status;
            final err = RegistryError(
              code: decoded.status == DeviceStoreStatus.unsupportedSchema
                  ? RegistryErrorCode.unsupportedSchema
                  : RegistryErrorCode.corruptedData,
              message:
                  decoded.errorMessage ?? 'Corrupted durable snapshot on conflict',
            );
            _lastError = err;
            onChanged?.call();
            return RegistryMutationResult(
              committed: false,
              revision: _snapshot.revision,
              error: err,
            );
          }
        }
        final reloaded = await _store.load();
        _localMutationEpoch += 1;
        _applyStoreLoadResult(reloaded);
        if (_status == DeviceStoreStatus.corrupted ||
            _status == DeviceStoreStatus.unsupportedSchema ||
            _status == DeviceStoreStatus.denied ||
            _status == DeviceStoreStatus.ioError) {
          onChanged?.call();
          return RegistryMutationResult(
            committed: false,
            revision: _snapshot.revision,
            error: _lastError,
          );
        }
        continue;
      }

      // Non-conflict failure (I/O error, storage denied, etc.):
      // NEVER mutate _snapshot or mark a clean cache entry!
      final errCode = switch (commitRes.status) {
        DeviceStoreStatus.denied => RegistryErrorCode.storageDenied,
        DeviceStoreStatus.corrupted => RegistryErrorCode.corruptedData,
        DeviceStoreStatus.unsupportedSchema =>
          RegistryErrorCode.unsupportedSchema,
        _ => RegistryErrorCode.ioFailure,
      };
      final err = RegistryError(
        code: errCode,
        message: commitRes.errorMessage ?? 'Device registry commit failed',
        retryable:
            errCode == RegistryErrorCode.ioFailure ||
            errCode == RegistryErrorCode.storageDenied,
      );
      _lastError = err;
      onChanged?.call();
      return RegistryMutationResult(
        committed: false,
        revision: current.revision,
        targetId: applied.targetId,
        error: err,
      );
    }

    const err = RegistryError(
      code: RegistryErrorCode.concurrencyExhausted,
      message: 'Exceeded CAS retry budget while committing registry command',
      retryable: true,
    );
    _lastError = err;
    onChanged?.call();
    return RegistryMutationResult(
      committed: false,
      revision: _snapshot.revision,
      error: err,
    );
  }

  _AppliedCommand _applyCommand(
    DeviceRegistrySnapshot current,
    RegistryCommand command,
  ) {
    return switch (command) {
      ClaimTargetCommand c => _applyClaim(current, c),
      IgnoreTargetCommand c => _applyIgnore(current, c),
      RestoreIgnoredTargetCommand c => _applyRestoreIgnored(current, c),
      ForgetTargetCommand c => _applyForget(current, c),
      RenameTargetCommand c => _applyRename(current, c),
      SetManualLanEndpointCommand c => _applySetManualLan(current, c),
      ApplyProbeMetadataCommand c => _applyProbeMetadata(current, c),
      RecordVerifiedAliasCommand c => _applyRecordVerifiedAlias(current, c),
    };
  }

  _AppliedCommand _applyClaim(
    DeviceRegistrySnapshot current,
    ClaimTargetCommand cmd,
  ) {
    if (cmd.deviceKey.trim().isEmpty) {
      return const _AppliedCommand(
        error: RegistryError(
          code: RegistryErrorCode.invalidInput,
          message: 'deviceKey must not be empty',
        ),
      );
    }
    final list = List<RememberedTarget>.from(current.targets);
    final idx = list.indexWhere((t) => t.matchesKey(cmd.deviceKey));
    final obs = activeObservationFor(cmd.deviceKey);

    if (idx >= 0) {
      final existing = list[idx];
      final updated = existing.copyWith(
        claimed: true,
        ignored: false,
        observedLocalName:
            existing.observedLocalName ?? cmd.observedLocalName ?? obs?.localName,
        hasMsd: existing.hasMsd || (cmd.hasMsd ?? obs?.hasMsd ?? false),
        batteryMv: existing.batteryMv ?? cmd.batteryMv ?? obs?.batteryMv,
        temperatureC:
            existing.temperatureC ?? cmd.temperatureC ?? obs?.temperatureC,
        manualLanEndpoint:
            existing.manualLanEndpoint ?? cmd.manualLanEndpoint ?? obs?.lanEndpoint,
        hardwareId: existing.hardwareId ?? cmd.hardwareId ?? obs?.hardwareId,
      );
      list[idx] = updated;
      return _AppliedCommand(
        next: DeviceRegistrySnapshot(
          revision: current.revision,
          nextMembershipGeneration: current.nextMembershipGeneration,
          targets: List.unmodifiable(list),
          extraRootFields: current.extraRootFields,
        ),
        targetId: updated.targetId,
        membershipGeneration: updated.membershipGeneration,
        profileRevision: updated.profileRevision,
      );
    }

    final gen = current.nextMembershipGeneration;
    final created = RememberedTarget(
      targetId: cmd.deviceKey,
      legacyDeviceKey: cmd.deviceKey,
      membershipGeneration: gen,
      bindingRevision: 1,
      hardwareId: cmd.hardwareId ?? obs?.hardwareId,
      claimed: true,
      ignored: false,
      observedLocalName: cmd.observedLocalName ?? obs?.localName,
      hasMsd: cmd.hasMsd ?? obs?.hasMsd ?? false,
      batteryMv: cmd.batteryMv ?? obs?.batteryMv,
      temperatureC: cmd.temperatureC ?? obs?.temperatureC,
      manualLanEndpoint: cmd.manualLanEndpoint ?? obs?.lanEndpoint,
    );
    list.add(created);
    return _AppliedCommand(
      next: DeviceRegistrySnapshot(
        revision: current.revision,
        nextMembershipGeneration: gen + 1,
        targets: List.unmodifiable(list),
        extraRootFields: current.extraRootFields,
      ),
      targetId: created.targetId,
      membershipGeneration: created.membershipGeneration,
      profileRevision: created.profileRevision,
    );
  }

  _AppliedCommand _applyIgnore(
    DeviceRegistrySnapshot current,
    IgnoreTargetCommand cmd,
  ) {
    if (cmd.deviceKey.trim().isEmpty) {
      return const _AppliedCommand(
        error: RegistryError(
          code: RegistryErrorCode.invalidInput,
          message: 'deviceKey must not be empty',
        ),
      );
    }
    final list = List<RememberedTarget>.from(current.targets);
    final idx = list.indexWhere((t) => t.matchesKey(cmd.deviceKey));
    final obs = activeObservationFor(cmd.deviceKey);

    if (idx >= 0) {
      final existing = list[idx];
      final updated = existing.copyWith(
        claimed: false,
        ignored: true,
        observedLocalName:
            existing.observedLocalName ?? cmd.observedLocalName ?? obs?.localName,
        hasMsd: existing.hasMsd || (cmd.hasMsd ?? obs?.hasMsd ?? false),
        batteryMv: existing.batteryMv ?? cmd.batteryMv ?? obs?.batteryMv,
        temperatureC:
            existing.temperatureC ?? cmd.temperatureC ?? obs?.temperatureC,
        manualLanEndpoint:
            existing.manualLanEndpoint ?? cmd.manualLanEndpoint ?? obs?.lanEndpoint,
      );
      list[idx] = updated;
      return _AppliedCommand(
        next: DeviceRegistrySnapshot(
          revision: current.revision,
          nextMembershipGeneration: current.nextMembershipGeneration,
          targets: List.unmodifiable(list),
          extraRootFields: current.extraRootFields,
        ),
        targetId: updated.targetId,
        membershipGeneration: updated.membershipGeneration,
        profileRevision: updated.profileRevision,
      );
    }

    final gen = current.nextMembershipGeneration;
    final created = RememberedTarget(
      targetId: cmd.deviceKey,
      legacyDeviceKey: cmd.deviceKey,
      membershipGeneration: gen,
      bindingRevision: 1,
      claimed: false,
      ignored: true,
      observedLocalName: cmd.observedLocalName ?? obs?.localName,
      hasMsd: cmd.hasMsd ?? obs?.hasMsd ?? false,
      batteryMv: cmd.batteryMv ?? obs?.batteryMv,
      temperatureC: cmd.temperatureC ?? obs?.temperatureC,
      manualLanEndpoint: cmd.manualLanEndpoint ?? obs?.lanEndpoint,
    );
    list.add(created);
    return _AppliedCommand(
      next: DeviceRegistrySnapshot(
        revision: current.revision,
        nextMembershipGeneration: gen + 1,
        targets: List.unmodifiable(list),
        extraRootFields: current.extraRootFields,
      ),
      targetId: created.targetId,
      membershipGeneration: created.membershipGeneration,
      profileRevision: created.profileRevision,
    );
  }

  _AppliedCommand _applyRestoreIgnored(
    DeviceRegistrySnapshot current,
    RestoreIgnoredTargetCommand cmd,
  ) {
    final list = List<RememberedTarget>.from(current.targets);
    final idx = list.indexWhere((t) => t.matchesKey(cmd.deviceKey));
    if (idx < 0 || !list[idx].ignored) {
      return _AppliedCommand(
        targetId: idx >= 0 ? list[idx].targetId : null,
        rejectedReason: 'not_ignored',
      );
    }
    final updated = list[idx].copyWith(ignored: false);
    list[idx] = updated;
    return _AppliedCommand(
      next: DeviceRegistrySnapshot(
        revision: current.revision,
        nextMembershipGeneration: current.nextMembershipGeneration,
        targets: List.unmodifiable(list),
        extraRootFields: current.extraRootFields,
      ),
      targetId: updated.targetId,
      membershipGeneration: updated.membershipGeneration,
      profileRevision: updated.profileRevision,
    );
  }

  _AppliedCommand _applyForget(
    DeviceRegistrySnapshot current,
    ForgetTargetCommand cmd,
  ) {
    final list = List<RememberedTarget>.from(current.targets);
    final idx = list.indexWhere((t) => t.matchesKey(cmd.deviceKey));
    if (idx < 0) {
      return const _AppliedCommand(rejectedReason: 'not_found');
    }
    final removed = list.removeAt(idx);
    // Keep nextMembershipGeneration monotonic (never decremented) so re-adding
    // the same target always receives a strictly higher generation.
    return _AppliedCommand(
      next: DeviceRegistrySnapshot(
        revision: current.revision,
        nextMembershipGeneration: current.nextMembershipGeneration,
        targets: List.unmodifiable(list),
        extraRootFields: current.extraRootFields,
      ),
      targetId: removed.targetId,
      membershipGeneration: removed.membershipGeneration,
      profileRevision: removed.profileRevision,
    );
  }

  _AppliedCommand _applyRename(
    DeviceRegistrySnapshot current,
    RenameTargetCommand cmd,
  ) {
    final list = List<RememberedTarget>.from(current.targets);
    final idx = list.indexWhere((t) => t.matchesKey(cmd.deviceKey));
    if (idx < 0) {
      return const _AppliedCommand(rejectedReason: 'not_found');
    }
    final normalized = cmd.label?.trim();
    final nextLabel =
        (normalized == null || normalized.isEmpty) ? null : normalized;
    final updated = list[idx].copyWith(userLabel: nextLabel);
    list[idx] = updated;
    return _AppliedCommand(
      next: DeviceRegistrySnapshot(
        revision: current.revision,
        nextMembershipGeneration: current.nextMembershipGeneration,
        targets: List.unmodifiable(list),
        extraRootFields: current.extraRootFields,
      ),
      targetId: updated.targetId,
      membershipGeneration: updated.membershipGeneration,
      profileRevision: updated.profileRevision,
    );
  }

  _AppliedCommand _applySetManualLan(
    DeviceRegistrySnapshot current,
    SetManualLanEndpointCommand cmd,
  ) {
    final key = 'lan:${cmd.endpoint.host}:${cmd.endpoint.port}';
    final trimmedName = cmd.name?.trim();
    final hasCustomName = trimmedName != null && trimmedName.isNotEmpty;
    final list = List<RememberedTarget>.from(current.targets);
    final idx = list.indexWhere((t) => t.matchesKey(key));

    if (idx >= 0) {
      final existing = list[idx];
      final updated = existing.copyWith(
        claimed: true,
        ignored: false,
        manualLanEndpoint: cmd.endpoint,
        userLabel: hasCustomName ? trimmedName : existing.userLabel,
        observedLocalName:
            existing.observedLocalName ?? '${cmd.endpoint.host}:${cmd.endpoint.port}',
        bindingRevision: existing.bindingRevision + 1,
      );
      list[idx] = updated;
      return _AppliedCommand(
        next: DeviceRegistrySnapshot(
          revision: current.revision,
          nextMembershipGeneration: current.nextMembershipGeneration,
          targets: List.unmodifiable(list),
          extraRootFields: current.extraRootFields,
        ),
        targetId: updated.targetId,
        membershipGeneration: updated.membershipGeneration,
        profileRevision: updated.profileRevision,
      );
    }

    final gen = current.nextMembershipGeneration;
    final created = RememberedTarget(
      targetId: key,
      legacyDeviceKey: key,
      membershipGeneration: gen,
      bindingRevision: 1,
      claimed: true,
      ignored: false,
      userLabel: hasCustomName ? trimmedName : null,
      observedLocalName:
          hasCustomName ? trimmedName : '${cmd.endpoint.host}:${cmd.endpoint.port}',
      manualLanEndpoint: cmd.endpoint,
    );
    list.add(created);
    return _AppliedCommand(
      next: DeviceRegistrySnapshot(
        revision: current.revision,
        nextMembershipGeneration: gen + 1,
        targets: List.unmodifiable(list),
        extraRootFields: current.extraRootFields,
      ),
      targetId: created.targetId,
      membershipGeneration: created.membershipGeneration,
      profileRevision: created.profileRevision,
    );
  }

  _AppliedCommand _applyProbeMetadata(
    DeviceRegistrySnapshot current,
    ApplyProbeMetadataCommand cmd,
  ) {
    if (cmd.config.panelWidth <= 0 || cmd.config.panelHeight <= 0) {
      return const _AppliedCommand(rejectedReason: 'invalid_profile');
    }
    final list = List<RememberedTarget>.from(current.targets);
    final idx = list.indexWhere((t) => t.matchesKey(cmd.deviceKey));
    if (idx < 0) {
      // Probes can NEVER create membership or revive a forgotten target.
      return const _AppliedCommand(rejectedReason: 'not_remembered');
    }
    final existing = list[idx];
    if (existing.membershipGeneration != cmd.expectedMembershipGeneration) {
      // Stale generation (e.g. forgotten and re-added before delayed probe returned).
      return _AppliedCommand(
        targetId: existing.targetId,
        membershipGeneration: existing.membershipGeneration,
        profileRevision: existing.profileRevision,
        rejectedReason: 'stale_membership_generation',
      );
    }
    if (cmd.expectedProfileRevision != null &&
        existing.profileRevision > cmd.expectedProfileRevision!) {
      return _AppliedCommand(
        targetId: existing.targetId,
        membershipGeneration: existing.membershipGeneration,
        profileRevision: existing.profileRevision,
        rejectedReason: 'stale_profile_revision',
      );
    }

    final merged = mergeCachedConfig(existing.cachedConfig, cmd.config);
    final configChanged = !_configsEqual(existing.cachedConfig, merged);

    var nextHardwareId = existing.hardwareId;
    var nextRoutes = existing.verifiedRoutes;
    var bindingChanged = false;

    if (cmd.hardwareId != null &&
        cmd.hardwareId!.isNotEmpty &&
        existing.hardwareId == null) {
      nextHardwareId = cmd.hardwareId;
      bindingChanged = true;
    }
    if (cmd.observedRoute != null &&
        !existing.verifiedRoutes.contains(cmd.observedRoute)) {
      nextRoutes = List.unmodifiable([...existing.verifiedRoutes, cmd.observedRoute!]);
      bindingChanged = true;
    }

    if (!configChanged && !bindingChanged) {
      return _AppliedCommand(
        targetId: existing.targetId,
        membershipGeneration: existing.membershipGeneration,
        profileRevision: existing.profileRevision,
        rejectedReason: 'unchanged',
      );
    }

    // Notice: userLabel, claimed, ignored, and membershipGeneration are NEVER touched!
    final updated = existing.copyWith(
      cachedConfig: merged,
      profileRevision:
          configChanged ? existing.profileRevision + 1 : existing.profileRevision,
      hardwareId: nextHardwareId,
      verifiedRoutes: nextRoutes,
      bindingRevision:
          bindingChanged ? existing.bindingRevision + 1 : existing.bindingRevision,
    );
    list[idx] = updated;
    return _AppliedCommand(
      next: DeviceRegistrySnapshot(
        revision: current.revision,
        nextMembershipGeneration: current.nextMembershipGeneration,
        targets: List.unmodifiable(list),
        extraRootFields: current.extraRootFields,
      ),
      targetId: updated.targetId,
      membershipGeneration: updated.membershipGeneration,
      profileRevision: updated.profileRevision,
    );
  }

  _AppliedCommand _applyRecordVerifiedAlias(
    DeviceRegistrySnapshot current,
    RecordVerifiedAliasCommand cmd,
  ) {
    final hw = cmd.hardwareId.trim();
    if (hw.isEmpty || cmd.deviceKey.trim().isEmpty) {
      return const _AppliedCommand(
        error: RegistryError(
          code: RegistryErrorCode.invalidInput,
          message: 'deviceKey and hardwareId must not be empty',
        ),
      );
    }
    final list = List<RememberedTarget>.from(current.targets);
    final keyIdx = list.indexWhere((t) => t.matchesKey(cmd.deviceKey));
    final hwIdx = list.indexWhere((t) => t.hardwareId == hw);

    if (keyIdx < 0 && hwIdx < 0) {
      return const _AppliedCommand(rejectedReason: 'not_remembered');
    }

    // Single target matched (either by key, by hardwareId, or both point to same target).
    if (keyIdx < 0 || hwIdx < 0 || keyIdx == hwIdx) {
      final idx = hwIdx >= 0 ? hwIdx : keyIdx;
      final existing = list[idx];
      if (existing.hardwareId != null && existing.hardwareId != hw) {
        // Conflicting hardware evidence on the same key: flag conflict!
        final flagged = existing.copyWith(
          identityConflict: true,
          conflictReason:
              'Key "${cmd.deviceKey}" presented conflicting hardwareId "$hw" vs "${existing.hardwareId}"',
          bindingRevision: existing.bindingRevision + 1,
        );
        list[idx] = flagged;
        return _AppliedCommand(
          next: DeviceRegistrySnapshot(
            revision: current.revision,
            nextMembershipGeneration: current.nextMembershipGeneration,
            targets: List.unmodifiable(list),
            extraRootFields: current.extraRootFields,
          ),
          targetId: flagged.targetId,
          membershipGeneration: flagged.membershipGeneration,
          profileRevision: flagged.profileRevision,
        );
      }

      final aliases = List<String>.from(existing.verifiedAliases);
      if (cmd.deviceKey != existing.targetId &&
          cmd.deviceKey != existing.legacyDeviceKey &&
          !aliases.contains(cmd.deviceKey)) {
        aliases.add(cmd.deviceKey);
      }
      final routes = List<VerifiedRouteBinding>.from(existing.verifiedRoutes);
      if (cmd.route != null && !routes.contains(cmd.route)) {
        routes.add(cmd.route!);
      }

      final updated = existing.copyWith(
        hardwareId: hw,
        verifiedAliases: List.unmodifiable(aliases),
        verifiedRoutes: List.unmodifiable(routes),
        bindingRevision: existing.bindingRevision + 1,
      );
      list[idx] = updated;
      return _AppliedCommand(
        next: DeviceRegistrySnapshot(
          revision: current.revision,
          nextMembershipGeneration: current.nextMembershipGeneration,
          targets: List.unmodifiable(list),
          extraRootFields: current.extraRootFields,
        ),
        targetId: updated.targetId,
        membershipGeneration: updated.membershipGeneration,
        profileRevision: updated.profileRevision,
      );
    }

    // Two distinct remembered targets are proven to share the same verified hardwareId.
    // Merge defensively: if user preferences conflict, preserve both records and flag conflict!
    final primary = list[hwIdx];
    final secondary = list[keyIdx];
    final labelsConflict = primary.userLabel != null &&
        secondary.userLabel != null &&
        primary.userLabel != secondary.userLabel;
    final prefsConflict = primary.claimed != secondary.claimed ||
        primary.ignored != secondary.ignored ||
        labelsConflict;

    if (prefsConflict) {
      const reason =
          'Verified hardware alias links two remembered targets with conflicting user preferences';
      list[hwIdx] = primary.copyWith(
        identityConflict: true,
        conflictReason: reason,
        bindingRevision: primary.bindingRevision + 1,
      );
      list[keyIdx] = secondary.copyWith(
        identityConflict: true,
        conflictReason: reason,
        bindingRevision: secondary.bindingRevision + 1,
      );
      return _AppliedCommand(
        next: DeviceRegistrySnapshot(
          revision: current.revision,
          nextMembershipGeneration: current.nextMembershipGeneration,
          targets: List.unmodifiable(list),
          extraRootFields: current.extraRootFields,
        ),
        targetId: primary.targetId,
        membershipGeneration: primary.membershipGeneration,
        profileRevision: primary.profileRevision,
      );
    }

    // Compatible preferences: consolidate secondary aliases & routes into primary.
    final mergedAliases = <String>{
      ...primary.verifiedAliases,
      secondary.legacyDeviceKey,
      ...secondary.verifiedAliases,
      cmd.deviceKey,
    }..remove(primary.targetId)
      ..remove(primary.legacyDeviceKey);

    final mergedRoutes = List<VerifiedRouteBinding>.from(primary.verifiedRoutes);
    for (final r in secondary.verifiedRoutes) {
      if (!mergedRoutes.contains(r)) mergedRoutes.add(r);
    }
    if (cmd.route != null && !mergedRoutes.contains(cmd.route)) {
      mergedRoutes.add(cmd.route!);
    }

    final mergedConfig = secondary.cachedConfig != null
        ? mergeCachedConfig(primary.cachedConfig, secondary.cachedConfig!)
        : primary.cachedConfig;
    final configChanged = !_configsEqual(primary.cachedConfig, mergedConfig);

    final consolidated = primary.copyWith(
      hardwareId: hw,
      verifiedAliases: List.unmodifiable(mergedAliases),
      verifiedRoutes: List.unmodifiable(mergedRoutes),
      userLabel: primary.userLabel ?? secondary.userLabel,
      observedLocalName:
          primary.observedLocalName ?? secondary.observedLocalName,
      manualLanEndpoint:
          primary.manualLanEndpoint ?? secondary.manualLanEndpoint,
      cachedConfig: mergedConfig,
      profileRevision: configChanged
          ? primary.profileRevision + 1
          : primary.profileRevision,
      bindingRevision: primary.bindingRevision + 1,
    );
    list[hwIdx] = consolidated;
    list.removeAt(keyIdx);
    return _AppliedCommand(
      next: DeviceRegistrySnapshot(
        revision: current.revision,
        nextMembershipGeneration: current.nextMembershipGeneration,
        targets: List.unmodifiable(list),
        extraRootFields: current.extraRootFields,
      ),
      targetId: consolidated.targetId,
      membershipGeneration: consolidated.membershipGeneration,
      profileRevision: consolidated.profileRevision,
    );
  }

  /// Preserves the existing cached config merge semantics: fills missing fields
  /// from [prev] while allowing a complete (`configReadOk`) update to supersede
  /// older values.
  static frb_ble.BleProbedTagConfig mergeCachedConfig(
    frb_ble.BleProbedTagConfig? prev,
    frb_ble.BleProbedTagConfig next,
  ) {
    if (prev == null) return next;
    final keepPrevScheme = !next.configReadOk && prev.configReadOk;
    return frb_ble.BleProbedTagConfig(
      deviceKey: prev.deviceKey.isNotEmpty ? prev.deviceKey : next.deviceKey,
      configReadOk: next.configReadOk || prev.configReadOk,
      panelWidth: next.panelWidth > 0 ? next.panelWidth : prev.panelWidth,
      panelHeight: next.panelHeight > 0 ? next.panelHeight : prev.panelHeight,
      colorSchemeWire: keepPrevScheme
          ? prev.colorSchemeWire
          : next.colorSchemeWire,
      hasCalibration: next.hasCalibration || prev.hasCalibration,
      driveModes: next.driveModes.isNotEmpty ? next.driveModes : prev.driveModes,
      friendlyName: (next.friendlyName?.isNotEmpty ?? false)
          ? next.friendlyName
          : prev.friendlyName,
      modelName: (next.modelName?.isNotEmpty ?? false)
          ? next.modelName
          : prev.modelName,
      manufacturerName: (next.manufacturerName?.isNotEmpty ?? false)
          ? next.manufacturerName
          : prev.manufacturerName,
      deviceLocation: (next.deviceLocation?.isNotEmpty ?? false)
          ? next.deviceLocation
          : prev.deviceLocation,
      activeWidthMm: next.activeWidthMm > 0
          ? next.activeWidthMm
          : prev.activeWidthMm,
      activeHeightMm: next.activeHeightMm > 0
          ? next.activeHeightMm
          : prev.activeHeightMm,
      screenDiagonalTenthsInch: next.screenDiagonalTenthsInch > 0
          ? next.screenDiagonalTenthsInch
          : prev.screenDiagonalTenthsInch,
      displayCount: next.displayCount > 0
          ? next.displayCount
          : prev.displayCount,
    );
  }

  static bool _configsEqual(
    frb_ble.BleProbedTagConfig? a,
    frb_ble.BleProbedTagConfig? b,
  ) {
    if (identical(a, b)) return true;
    if (a == null || b == null) return false;
    if (a.configReadOk != b.configReadOk ||
        a.panelWidth != b.panelWidth ||
        a.panelHeight != b.panelHeight ||
        a.colorSchemeWire != b.colorSchemeWire ||
        a.hasCalibration != b.hasCalibration ||
        a.friendlyName != b.friendlyName ||
        a.modelName != b.modelName ||
        a.manufacturerName != b.manufacturerName ||
        a.deviceLocation != b.deviceLocation ||
        a.activeWidthMm != b.activeWidthMm ||
        a.activeHeightMm != b.activeHeightMm ||
        a.screenDiagonalTenthsInch != b.screenDiagonalTenthsInch ||
        a.displayCount != b.displayCount ||
        a.driveModes.length != b.driveModes.length) {
      return false;
    }
    for (var i = 0; i < a.driveModes.length; i++) {
      final ma = a.driveModes[i];
      final mb = b.driveModes[i];
      if (ma.modeIndex != mb.modeIndex ||
          ma.colorSchemeWire != mb.colorSchemeWire ||
          ma.passes != mb.passes ||
          ma.supported != mb.supported ||
          ma.name != mb.name) {
        return false;
      }
    }
    return true;
  }
}

class _AppliedCommand {
  const _AppliedCommand({
    this.next,
    this.targetId,
    this.membershipGeneration,
    this.profileRevision,
    this.rejectedReason,
    this.error,
  });

  final DeviceRegistrySnapshot? next;
  final String? targetId;
  final int? membershipGeneration;
  final int? profileRevision;
  final String? rejectedReason;
  final RegistryError? error;
}
