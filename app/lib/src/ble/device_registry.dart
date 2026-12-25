import 'dart:async';

import '../rust/ble.dart' as frb_ble;
import 'device_registry_models.dart';
import 'discovery_observation_table.dart';
import 'remembered_device_store.dart';

export 'discovery_observation_table.dart';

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
           : DeviceStoreStatus.absent {
    _observationTable = DiscoveryObservationTable(
      clock: _clock,
      observationTtl: observationTtl,
      maxTransientObservations: maxTransientObservations,
    );
  }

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

  // Ephemeral observations owned by the isolated observation table.
  late final DiscoveryObservationTable _observationTable;
  Set<String> _companionPresentMacs = const <String>{};

  /// Updates the set of hardware MACs currently reported as physically present
  /// by Android `CompanionDeviceManager` (`OD-183`). Returns `true` and notifies
  /// listeners when the normalized set changes.
  bool updateCompanionPresentMacs(Iterable<String> macs) {
    final normalized = <String>{};
    for (final raw in macs) {
      final mac = normalizeHardwareMac(raw);
      if (mac != null) {
        normalized.add(mac);
      }
    }
    if (normalized.length == _companionPresentMacs.length &&
        normalized.containsAll(_companionPresentMacs)) {
      return false;
    }
    _companionPresentMacs = Set<String>.unmodifiable(normalized);
    onChanged?.call();
    return true;
  }

  DiscoveryObservationReadView get observations => _observationTable;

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
    _observationTable.beginBleScan(scanGeneration);
    onChanged?.call();
  }

  void endBleScan([BigInt? scanGeneration]) {
    _observationTable.endBleScan(scanGeneration);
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
    final recorded = _observationTable.recordBleObservation(
      scanGeneration: scanGeneration,
      deviceKey: deviceKey,
      isRemembered: isRemembered,
      localName: localName,
      rssi: rssi,
      hasMsd: hasMsd,
      batteryMv: batteryMv,
      temperatureC: temperatureC,
      hardwareId: hardwareId,
    );
    if (recorded) {
      onChanged?.call();
    }
    return recorded;
  }

  /// Starts a new LAN discovery pass and returns its generation token.
  int beginLanDiscovery() => _observationTable.beginLanDiscovery();

  /// Records a LAN mDNS discovery observation if [lanGeneration] is current.
  /// Returns `false` if dropped as stale. Never writes to storage.
  bool recordLanObservation({
    required int lanGeneration,
    required String deviceKey,
    required LanEndpoint endpoint,
    String? localName,
    bool hasMsd = false,
    int? batteryMv,
    int? temperatureC,
    String? hardwareId,
  }) {
    final recorded = _observationTable.recordLanObservation(
      lanGeneration: lanGeneration,
      deviceKey: deviceKey,
      endpoint: endpoint,
      isRemembered: isRemembered,
      localName: localName,
      hasMsd: hasMsd,
      batteryMv: batteryMv,
      temperatureC: temperatureC,
      hardwareId: hardwareId,
    );
    if (recorded) {
      onChanged?.call();
    }
    return recorded;
  }

  /// Removes expired observations according to [_clock].
  int pruneExpiredObservations({DateTime? now}) =>
      _observationTable.pruneExpired(now: now);

  DiscoveryObservation? activeObservationFor(String key) =>
      _observationTable.observationAt(key, _clock());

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
    if (_observationTable.isKeyHeardAt(key, now)) return true;
    final target = findRememberedTarget(key);
    if (target == null) {
      final hwId = normalizeHardwareMac(key);
      if (hwId != null) {
        for (final obs in _observationTable.activeObservationsAt(now)) {
          final obsHw = obs.hardwareId ?? normalizeHardwareMac(obs.deviceKey);
          if (obsHw == hwId &&
              _observationTable.isKeyHeardAt(obs.deviceKey, now)) {
            return true;
          }
        }
      }
      return false;
    }
    if (_observationTable.isKeyHeardAt(target.legacyDeviceKey, now)) {
      return true;
    }
    for (final alias in target.verifiedAliases) {
      if (_observationTable.isKeyHeardAt(alias, now)) return true;
    }
    for (final route in target.verifiedRoutes) {
      if (_observationTable.isKeyHeardAt(route.address, now)) return true;
    }
    final effectiveHwId =
        target.hardwareId ?? normalizeHardwareMac(target.legacyDeviceKey);
    if (effectiveHwId != null &&
        _companionPresentMacs.contains(effectiveHwId)) {
      return true;
    }
    if (effectiveHwId != null) {
      for (final obs in _observationTable.activeObservationsAt(now)) {
        final obsHw = obs.hardwareId ?? normalizeHardwareMac(obs.deviceKey);
        if (obsHw == effectiveHwId &&
            _observationTable.isKeyHeardAt(obs.deviceKey, now)) {
          return true;
        }
      }
    }
    return false;
  }

  LanEndpoint? lanEndpointFor(String key) {
    final target = findRememberedTarget(key);
    if (target != null) {
      if (target.manualLanEndpoint != null) return target.manualLanEndpoint;
      // Prefer live active mDNS observations over persisted verifiedRoutes so
      // DHCP IP rotations take effect immediately without latching old IPs.
      final obs = activeObservationFor(target.legacyDeviceKey);
      if (obs?.lanEndpoint != null) return obs!.lanEndpoint;
      for (final alias in target.verifiedAliases) {
        final aliasObs = activeObservationFor(alias);
        if (aliasObs?.lanEndpoint != null) return aliasObs!.lanEndpoint;
      }
      if (target.hardwareId != null) {
        final now = _clock();
        for (final o in _observationTable.activeObservationsAt(now)) {
          if (o.hardwareId == target.hardwareId && o.lanEndpoint != null) {
            return o.lanEndpoint;
          }
        }
      }
      for (var i = target.verifiedRoutes.length - 1; i >= 0; i--) {
        final route = target.verifiedRoutes[i];
        if (route.lanEndpoint != null) return route.lanEndpoint;
      }
    }
    final direct = activeObservationFor(key);
    if (direct?.lanEndpoint != null) return direct!.lanEndpoint;
    final hwId = direct?.hardwareId ?? normalizeHardwareMac(key);
    if (hwId != null) {
      final now = _clock();
      for (final o in _observationTable.activeObservationsAt(now)) {
        if (o.hardwareId == hwId && o.lanEndpoint != null) {
          return o.lanEndpoint;
        }
      }
    }
    return null;
  }

  bool isLanDevice(String key) => lanEndpointFor(key) != null;

  /// Returns `true` iff [key] currently has a live, non-expired LAN route
  /// observed via mDNS/SRP discovery (`OD-183`).
  bool hasReachableLanRoute(String key) => reachableLanEndpointFor(key) != null;

  /// Returns the preferred live, non-expired LAN endpoint for [key], if any
  /// (`OD-183`). Prefers a non-Thread (Wi-Fi) route when both exist, and
  /// prefers endpoints carrying explicit `linkClass` metadata.
  LanEndpoint? reachableLanEndpointFor(String key) {
    final res = resolveTarget(key);
    LanEndpoint? best;
    for (final r in res.routes) {
      if ((r.kind != RegistryRouteKind.lan &&
              r.kind != RegistryRouteKind.manualLan) ||
          !r.reachable ||
          r.lanEndpoint == null) {
        continue;
      }
      final ep = r.lanEndpoint!;
      if (best == null) {
        best = ep;
      } else if (best.isThreadLink && !ep.isThreadLink) {
        best = ep;
      } else if (best.linkClass == null && ep.linkClass != null &&
          best.isThreadLink == ep.isThreadLink) {
        best = ep;
      }
    }
    return best;
  }

  /// Reachability-aware alias for [hasReachableLanRoute] (`OD-183`).
  bool isLanReachable(String key) => hasReachableLanRoute(key);

  frb_ble.ProbedDisplayConfig? cachedConfigFor(String key) =>
      findRememberedTarget(key)?.cachedConfig;

  /// Projects remembered targets + active transient observations into a
  /// read-only list of [frb_ble.DiscoveredDisplay]s assembled by stable identity.
  List<frb_ble.DiscoveredDisplay> get projectedTags {
    final now = _clock();

    final out = <frb_ble.DiscoveredDisplay>[];
    final coveredObsKeys = <String>{};

    for (final t in _snapshot.targets) {
      DiscoveryObservation? bestObs;
      int? bestRssi;
      void considerObs(DiscoveryObservation obs) {
        coveredObsKeys.add(obs.deviceKey);
        if (obs.rssi != null && (bestRssi == null || obs.rssi! > bestRssi!)) {
          bestRssi = obs.rssi;
        }
        if (bestObs == null || obs.observedAt.isAfter(bestObs!.observedAt)) {
          bestObs = obs;
        }
      }

      void consider(String k) {
        coveredObsKeys.add(k);
        final obs = _observationTable.observationAt(k, now);
        if (obs != null) {
          considerObs(obs);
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
      final effectiveHw =
          t.hardwareId ?? normalizeHardwareMac(t.legacyDeviceKey);
      if (effectiveHw != null) {
        for (final obs in _observationTable.activeObservationsAt(now)) {
          final obsHw = obs.hardwareId ?? normalizeHardwareMac(obs.deviceKey);
          if (obsHw == effectiveHw) {
            considerObs(obs);
          }
        }
      }

      final heard = isHeard(t.legacyDeviceKey);
      out.add(
        frb_ble.DiscoveredDisplay(
          deviceKey: t.legacyDeviceKey,
          scanGeneration: bestObs?.scanGeneration ?? BigInt.zero,
          localName: t.effectiveName ?? bestObs?.localName,
          rssi: heard ? (bestRssi ?? bestObs?.rssi) : null,
          hasMsd: bestObs?.hasMsd ?? t.hasMsd,
          batteryMv: bestObs?.batteryMv ?? t.batteryMv,
          temperatureC: bestObs?.temperatureC ?? t.temperatureC,
        ),
      );
    }

    // Group remaining transient observations by verified hardwareId so a
    // single physical display discovered over both BLE and LAN projects as one
    // unified card (preferring the BLE key as the primary deviceKey while
    // retaining all routes via lanEndpointFor / resolveTarget).
    final transientByHw = <String, List<DiscoveryObservation>>{};
    final unkeyedTransient = <DiscoveryObservation>[];
    for (final obs in _observationTable.activeObservationsAt(now)) {
      if (coveredObsKeys.contains(obs.deviceKey)) continue;
      final hw = obs.hardwareId;
      if (hw != null && hw.isNotEmpty) {
        // Also fold into a remembered target if hardwareId matches.
        final rememberedMatch = _snapshot.targets
            .where((t) => t.hardwareId == hw)
            .toList(growable: false);
        if (rememberedMatch.length == 1) {
          continue;
        }
        transientByHw.putIfAbsent(hw, () => []).add(obs);
      } else {
        unkeyedTransient.add(obs);
      }
    }

    for (final group in transientByHw.values) {
      final bleObs = group
          .where((o) => o.source == RegistryRouteKind.ble)
          .firstOrNull;
      final primary = bleObs ?? group.first;
      String? localName = primary.localName;
      int? rssi = primary.rssi;
      var hasMsd = primary.hasMsd;
      int? batteryMv = primary.batteryMv;
      int? temperatureC = primary.temperatureC;
      BigInt scanGen = primary.scanGeneration ?? BigInt.zero;
      for (final o in group) {
        localName ??= o.localName;
        rssi ??= o.rssi;
        hasMsd = hasMsd || o.hasMsd;
        batteryMv ??= o.batteryMv;
        temperatureC ??= o.temperatureC;
        final og = o.scanGeneration;
        if (og != null && og > scanGen) scanGen = og;
      }
      out.add(
        frb_ble.DiscoveredDisplay(
          deviceKey: primary.deviceKey,
          scanGeneration: scanGen,
          localName: localName,
          rssi: rssi,
          hasMsd: hasMsd,
          batteryMv: batteryMv,
          temperatureC: temperatureC,
        ),
      );
    }

    for (final obs in unkeyedTransient) {
      out.add(obs.toDiscoveredTag());
    }

    return List.unmodifiable(out);
  }

  /// Unignored tags with claimed targets sorted first (preserving existing order).
  List<frb_ble.DiscoveredDisplay> get visibleTags {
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

  List<frb_ble.DiscoveredDisplay> get ignoredTags => List.unmodifiable(
    projectedTags.where((tag) => isIgnored(tag.deviceKey)),
  );

  /// Finds a projected tag by `targetId`, `legacyDeviceKey`, or verified alias.
  /// Works even when the target is remembered and offline with zero live routes.
  frb_ble.DiscoveredDisplay? findProjectedTag(String keyOrTargetId) {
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
  /// Pure read-only decision over [_snapshot] and [_observationTable]: mutates
  /// neither membership nor observations, and never falls back to an unrelated
  /// device on missing, ambiguous, or conflicted identity.
  TargetResolution resolveTarget(String keyOrTargetId) =>
      resolveTargetFromSnapshot(
        snapshot: _snapshot,
        observations: _observationTable,
        keyOrTargetId: keyOrTargetId,
        now: _clock(),
        companionPresentMacs: _companionPresentMacs,
      );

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

    if (readOnlyMembership && command is! ApplyProbeMetadataCommand) {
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
    final hwIdx = list.indexWhere(
      (t) =>
          t.hardwareId == hw ||
          (t.hardwareId == null && normalizeHardwareMac(t.legacyDeviceKey) == hw),
    );
    final keyIdx = list.indexWhere((t) => t.matchesKey(cmd.deviceKey));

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
      if (cmd.route != null) {
        _upsertVerifiedRoute(routes, cmd.route!);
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
      _upsertVerifiedRoute(mergedRoutes, r);
    }
    if (cmd.route != null) {
      _upsertVerifiedRoute(mergedRoutes, cmd.route!);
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
  static frb_ble.ProbedDisplayConfig mergeCachedConfig(
    frb_ble.ProbedDisplayConfig? prev,
    frb_ble.ProbedDisplayConfig next,
  ) {
    if (prev == null) return next;
    final keepPrevScheme = !next.configReadOk && prev.configReadOk;
    return frb_ble.ProbedDisplayConfig(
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
      capacityEstimatorWire:
          next.capacityEstimatorWire ?? prev.capacityEstimatorWire,
      powerModeWire: next.powerModeWire ?? prev.powerModeWire,
    );
  }

  static void _upsertVerifiedRoute(
    List<VerifiedRouteBinding> routes,
    VerifiedRouteBinding incoming,
  ) {
    final existingIdx = routes.indexWhere(
      (r) => r.kind == incoming.kind && r.address == incoming.address,
    );
    if (existingIdx >= 0) {
      routes[existingIdx] = incoming;
    } else {
      routes.add(incoming);
    }
  }

  static bool _configsEqual(
    frb_ble.ProbedDisplayConfig? a,
    frb_ble.ProbedDisplayConfig? b,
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
        a.capacityEstimatorWire != b.capacityEstimatorWire ||
        a.powerModeWire != b.powerModeWire ||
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
