// ignore_for_file: prefer_initializing_formals
import 'device_registry_models.dart';

final RegExp _macHexPattern = RegExp(r'^[0-9A-F]{2}(?::[0-9A-F]{2}){5}$');

/// Normalizes a 6-octet colon-separated hex MAC address (optionally prefixed
/// with `ble:` or `lan:`) to uppercase `XX:XX:XX:XX:XX:XX`. Returns `null` for
/// non-MAC identifiers (such as iOS UUIDs or `host:port` strings) and the
/// all-zero sentinel MAC `00:00:00:00:00:00`.
String? normalizeHardwareMac(String? raw) {
  if (raw == null) return null;
  var cleaned = raw.trim().toUpperCase();
  if (cleaned.startsWith('BLE:')) {
    cleaned = cleaned.substring(4);
  } else if (cleaned.startsWith('LAN:')) {
    cleaned = cleaned.substring(4);
  }
  if (cleaned == '00:00:00:00:00:00') return null;
  return _macHexPattern.hasMatch(cleaned) ? cleaned : null;
}

/// Read-only view over active discovery observations at a given timestamp
/// (`OD-161` Item 7). Callers such as [resolveTargetFromSnapshot] cannot mutate
/// observations, membership, or durable storage.
abstract interface class DiscoveryObservationReadView {
  /// Returns the observation for [key] if present and not expired at [now],
  /// without mutating the underlying table.
  DiscoveryObservation? observationAt(String key, DateTime now);

  /// Returns `true` iff [key] has a non-expired observation heard during the
  /// active BLE scan or LAN discovery pass at [now].
  bool isKeyHeardAt(String key, DateTime now);

  /// Iterates over all observations that are not expired at [now], without
  /// mutating the underlying table.
  Iterable<DiscoveryObservation> activeObservationsAt(DateTime now);
}

/// Ephemeral, TTL- and capacity-bounded table of BLE and LAN discovery
/// observations (`OD-161` Item 7).
///
/// Structurally isolated from `DeviceRegistryStore` and `RegistryCommand` so a
/// discovery event can never directly claim, rename, or persist a device.
class DiscoveryObservationTable implements DiscoveryObservationReadView {
  DiscoveryObservationTable({
    required DateTime Function() clock,
    this.observationTtl = const Duration(minutes: 5),
    this.maxTransientObservations = 128,
  }) : _clock = clock;

  final DateTime Function() _clock;
  final Duration observationTtl;
  final int maxTransientObservations;

  final Map<String, DiscoveryObservation> _observations = {};
  BigInt? _activeBleScanGen;
  final Set<String> _heardInCurrentBleScan = {};
  int _activeLanDiscoveryGen = 0;
  final Set<String> _heardInLanDiscovery = {};

  int get length => _observations.length;

  void beginBleScan(BigInt scanGeneration) {
    _activeBleScanGen = scanGeneration;
    _heardInCurrentBleScan.clear();
    pruneExpired();
  }

  void endBleScan([BigInt? scanGeneration]) {
    if (scanGeneration == null || _activeBleScanGen == scanGeneration) {
      _activeBleScanGen = null;
    }
  }

  /// Records a BLE advertisement observation if [scanGeneration] matches the
  /// active scan. Returns `false` if dropped as stale.
  bool recordBleObservation({
    required BigInt scanGeneration,
    required String deviceKey,
    required bool Function(String key) isRemembered,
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
    pruneExpired(now: now);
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
    _enforceCapacity(isRemembered);
    return true;
  }

  /// Starts a new LAN discovery pass and returns its generation token.
  int beginLanDiscovery() {
    _activeLanDiscoveryGen += 1;
    _heardInLanDiscovery.clear();
    pruneExpired();
    return _activeLanDiscoveryGen;
  }

  /// Records a LAN mDNS discovery observation if [lanGeneration] is current.
  /// Returns `false` if dropped as stale.
  bool recordLanObservation({
    required int lanGeneration,
    required String deviceKey,
    required LanEndpoint endpoint,
    required bool Function(String key) isRemembered,
    String? localName,
    bool hasMsd = false,
    int? batteryMv,
    int? temperatureC,
    String? hardwareId,
  }) {
    if (lanGeneration != _activeLanDiscoveryGen) {
      return false;
    }
    final now = _clock();
    pruneExpired(now: now);
    final prev = _observations[deviceKey];
    _observations[deviceKey] = DiscoveryObservation(
      deviceKey: deviceKey,
      source: RegistryRouteKind.lan,
      observedAt: now,
      expiresAt: now.add(observationTtl),
      localName: (localName != null && localName.isNotEmpty)
          ? localName
          : (prev?.localName ?? '${endpoint.host}:${endpoint.port}'),
      hasMsd: hasMsd || (prev?.hasMsd ?? false),
      batteryMv: batteryMv ?? prev?.batteryMv,
      temperatureC: temperatureC ?? prev?.temperatureC,
      lanEndpoint: endpoint,
      hardwareId: hardwareId ?? prev?.hardwareId,
    );
    _heardInLanDiscovery.add(deviceKey);
    _enforceCapacity(isRemembered);
    return true;
  }

  /// Removes expired observations according to [now] (defaults to [_clock]).
  int pruneExpired({DateTime? now}) {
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

  void _enforceCapacity(bool Function(String key) isRemembered) {
    if (_observations.length <= maxTransientObservations) return;
    // Evict oldest transient (non-remembered) observations first.
    final candidates =
        _observations.values.where((o) => !isRemembered(o.deviceKey)).toList()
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

  @override
  DiscoveryObservation? observationAt(String key, DateTime now) {
    final obs = _observations[key];
    if (obs == null || obs.isExpiredAt(now)) return null;
    return obs;
  }

  @override
  bool isKeyHeardAt(String key, DateTime now) {
    final obs = _observations[key];
    if (obs == null || obs.isExpiredAt(now)) return false;
    return _heardInCurrentBleScan.contains(key) ||
        _heardInLanDiscovery.contains(key);
  }

  @override
  Iterable<DiscoveryObservation> activeObservationsAt(DateTime now) =>
      _observations.values.where((obs) => !obs.isExpiredAt(now));
}

/// Pure, read-only target resolution over an immutable [DeviceRegistrySnapshot]
/// and read-only [DiscoveryObservationReadView] (`OD-161` Item 7).
///
/// Mutates neither membership nor observations, and never falls back to an
/// unrelated device on missing, ambiguous, or conflicted identity.
TargetResolution resolveTargetFromSnapshot({
  required DeviceRegistrySnapshot snapshot,
  required DiscoveryObservationReadView observations,
  required String keyOrTargetId,
  required DateTime now,
  Set<String> companionPresentMacs = const <String>{},
}) {
  final matches = <RememberedTarget>[];
  for (final t in snapshot.targets) {
    if (t.matchesKey(keyOrTargetId)) {
      matches.add(t);
    }
  }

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
    final effectiveHwId =
        t.hardwareId ?? normalizeHardwareMac(t.legacyDeviceKey);
    final companionPresent =
        effectiveHwId != null && companionPresentMacs.contains(effectiveHwId);

    for (final vr in t.verifiedRoutes) {
      var obs = observations.observationAt(vr.address, now);
      if (obs == null && effectiveHwId != null) {
        for (final candidate in observations.activeObservationsAt(now)) {
          if (candidate.source != vr.kind) continue;
          final candHw =
              candidate.hardwareId ?? normalizeHardwareMac(candidate.deviceKey);
          if (candHw == effectiveHwId) {
            obs = candidate;
            break;
          }
        }
      }
      seenAddresses.add('${vr.kind.name}:${vr.address}');
      if (obs != null) {
        seenAddresses.add('${obs.source.name}:${obs.deviceKey}');
      }
      routes.add(
        RouteCandidate(
          kind: vr.kind,
          address: vr.address,
          verified: true,
          reachable:
              obs != null ||
              (vr.kind == RegistryRouteKind.ble && companionPresent),
          lanEndpoint: obs?.lanEndpoint ?? vr.lanEndpoint,
          lastSeenAt: obs?.observedAt,
          rssi: obs?.rssi,
        ),
      );
    }

    void addObserved(DiscoveryObservation obs) {
      final sig = '${obs.source.name}:${obs.deviceKey}';
      if (seenAddresses.contains(sig)) return;
      seenAddresses.add(sig);
      final obsHw = obs.hardwareId ?? normalizeHardwareMac(obs.deviceKey);
      routes.add(
        RouteCandidate(
          kind: obs.source,
          address: obs.deviceKey,
          verified: effectiveHwId != null && obsHw == effectiveHwId,
          reachable: true,
          lanEndpoint: obs.lanEndpoint,
          lastSeenAt: obs.observedAt,
          rssi: obs.rssi,
        ),
      );
    }

    void addObservedIfPresent(String k) {
      final obs = observations.observationAt(k, now);
      if (obs != null) {
        addObserved(obs);
      }
    }

    addObservedIfPresent(t.legacyDeviceKey);
    for (final alias in t.verifiedAliases) {
      addObservedIfPresent(alias);
    }

    // Fold active BLE and LAN observations matched by hardwareId so remembered
    // `lan:<MAC>` targets resolve live BLE routes and vice versa (`OD-183`).
    if (effectiveHwId != null) {
      for (final obs in observations.activeObservationsAt(now)) {
        final obsHw = obs.hardwareId ?? normalizeHardwareMac(obs.deviceKey);
        if (obsHw == effectiveHwId) {
          addObserved(obs);
        }
      }
    }

    // If Android CompanionDeviceManager reports this hardware MAC as physically
    // present (`CDM · Ready`) and no BLE route is already reachable, surface a
    // reachable BLE candidate with unknown RSSI (`rssi: null`) so `Auto` can
    // route directly over fast BLE even without an active BLE scan (`OD-183`).
    if (companionPresent &&
        !routes.any((r) => r.kind == RegistryRouteKind.ble && r.reachable)) {
      final bleSig = '${RegistryRouteKind.ble.name}:$effectiveHwId';
      if (!seenAddresses.contains(bleSig)) {
        seenAddresses.add(bleSig);
        routes.add(
          RouteCandidate(
            kind: RegistryRouteKind.ble,
            address: effectiveHwId,
            verified: true,
            reachable: true,
          ),
        );
      }
    }

    if (t.manualLanEndpoint != null) {
      final manualAddr =
          'lan:${t.manualLanEndpoint!.host}:${t.manualLanEndpoint!.port}';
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
      hardwareId: effectiveHwId,
      routes: List.unmodifiable(routes),
      cachedConfig: t.cachedConfig,
    );
  }

  final obs = observations.observationAt(keyOrTargetId, now);
  if (obs != null) {
    final effectiveHwId = obs.hardwareId ?? normalizeHardwareMac(obs.deviceKey);
    final routes = <RouteCandidate>[
      RouteCandidate(
        kind: obs.source,
        address: obs.deviceKey,
        verified: false,
        reachable: true,
        lanEndpoint: obs.lanEndpoint,
        lastSeenAt: obs.observedAt,
        rssi: obs.rssi,
      ),
    ];
    final seen = <String>{'${obs.source.name}:${obs.deviceKey}'};
    if (effectiveHwId != null) {
      for (final sibling in observations.activeObservationsAt(now)) {
        final sibHw =
            sibling.hardwareId ?? normalizeHardwareMac(sibling.deviceKey);
        if (sibHw != effectiveHwId) continue;
        final sig = '${sibling.source.name}:${sibling.deviceKey}';
        if (!seen.add(sig)) continue;
        routes.add(
          RouteCandidate(
            kind: sibling.source,
            address: sibling.deviceKey,
            verified: false,
            reachable: true,
            lanEndpoint: sibling.lanEndpoint,
            lastSeenAt: sibling.observedAt,
            rssi: sibling.rssi,
          ),
        );
      }
    }
    return TargetResolution(
      status: TargetResolutionStatus.transientOnly,
      requestedKey: keyOrTargetId,
      targetId: obs.deviceKey,
      hardwareId: effectiveHwId,
      routes: List.unmodifiable(routes),
    );
  }

  return TargetResolution(
    status: TargetResolutionStatus.missing,
    requestedKey: keyOrTargetId,
  );
}
