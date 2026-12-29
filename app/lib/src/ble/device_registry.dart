import 'dart:async';

import '../rust/ble.dart' as frb_ble;
import 'device_registry_models.dart';
import 'discovery_observation_table.dart';
import 'remembered_device_store.dart';

export 'discovery_observation_table.dart';

part 'device_registry_projection.dart';
part 'device_registry_commands_apply.dart';
part 'device_registry_alias_apply.dart';

sealed class _RegistryLoadState {
  const _RegistryLoadState();
}

final class _RegistryUnloaded extends _RegistryLoadState {
  const _RegistryUnloaded();
}

final class _RegistryLoaded extends _RegistryLoadState {
  const _RegistryLoaded();
}

/// Single source of truth for remembered tag membership, user preferences,
/// verified aliases, cached display profiles, and bounded transient discovery
/// observations (`OD-148`).
///
/// Key invariants:
/// - Remembered membership and preferences live in [_snapshot] and are mutated
///   exclusively via key-scoped [RegistryCommand]s committed with optimistic
///   concurrency control (revision-checked CAS) against [_store].
/// - Transient discovery observations live in [_observationTable], are bounded
///   by TTL and capacity, and NEVER trigger durable writes.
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
  _RegistryLoadState _loadState = const _RegistryUnloaded();
  bool get _loaded => _loadState is _RegistryLoaded;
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
    _loadState = const _RegistryLoaded();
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
            message:
                decoded.errorMessage ?? 'Corrupted device registry payload',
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

  RememberedTarget? findRememberedTarget(String keyOrTargetId) =>
      _findRememberedTargetImpl(keyOrTargetId);
  bool isRemembered(String key) => findRememberedTarget(key) != null;
  bool isClaimed(String key) => findRememberedTarget(key)?.claimed ?? false;
  bool isIgnored(String key) => findRememberedTarget(key)?.ignored ?? false;
  String? userLabelFor(String key) => findRememberedTarget(key)?.userLabel;
  int membershipGenerationFor(String key) =>
      findRememberedTarget(key)?.membershipGeneration ?? 0;

  bool isHeard(String key) => _isHeardImpl(key);
  LanEndpoint? lanEndpointFor(String key) => _lanEndpointForImpl(key);
  bool isLanDevice(String key) => lanEndpointFor(key) != null;

  /// Returns `true` iff [key] currently has a live, non-expired LAN route
  /// observed via mDNS/SRP discovery (`OD-183`).
  bool hasReachableLanRoute(String key) => reachableLanEndpointFor(key) != null;

  /// Returns the preferred live, non-expired LAN endpoint for [key], if any
  /// (`OD-183`). Prefers a non-Thread (Wi-Fi) route when both exist, and
  /// prefers endpoints carrying explicit `linkClass` metadata.
  LanEndpoint? reachableLanEndpointFor(String key) =>
      _reachableLanEndpointForImpl(key);

  /// Reachability-aware alias for [hasReachableLanRoute] (`OD-183`).
  bool isLanReachable(String key) => hasReachableLanRoute(key);

  frb_ble.ProbedDisplayConfig? cachedConfigFor(String key) =>
      findRememberedTarget(key)?.cachedConfig;

  /// Projects remembered targets + active transient observations into a
  /// read-only list of [frb_ble.DiscoveredDisplay]s assembled by stable identity.
  List<frb_ble.DiscoveredDisplay> get projectedTags => _projectedTagsImpl;

  /// Unignored tags with claimed targets sorted first (preserving existing order).
  List<frb_ble.DiscoveredDisplay> get visibleTags => _visibleTagsImpl;

  List<frb_ble.DiscoveredDisplay> get ignoredTags =>
      List.unmodifiable(projectedTags.where((tag) => isIgnored(tag.deviceKey)));

  /// Finds a projected tag by `targetId`, `legacyDeviceKey`, or verified alias.
  /// Works even when the target is remembered and offline with zero live routes.
  frb_ble.DiscoveredDisplay? findProjectedTag(String keyOrTargetId) =>
      _findProjectedTagImpl(keyOrTargetId);

  /// Exports stable canonical identity, membership/profile revisions, and
  /// route candidates for OD-149 transport admission and saved mirror rules.
  TargetResolution resolveTarget(String keyOrTargetId) =>
      resolveTargetFromSnapshot(
        snapshot: _snapshot,
        observations: _observationTable,
        keyOrTargetId: keyOrTargetId,
        now: _clock(),
        companionPresentMacs: _companionPresentMacs,
      );

  /// Preserves the existing cached config merge semantics: fills missing fields
  /// from [prev] while allowing a complete (`configReadOk`) update to supersede
  /// older values.
  static frb_ble.ProbedDisplayConfig mergeCachedConfig(
    frb_ble.ProbedDisplayConfig? prev,
    frb_ble.ProbedDisplayConfig next,
  ) => _DeviceRegistryProjection._mergeCachedConfigImpl(prev, next);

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
        if (commitRes.currentJson != null &&
            commitRes.currentJson!.isNotEmpty) {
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
                  decoded.errorMessage ??
                  'Corrupted durable snapshot on conflict',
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
}
