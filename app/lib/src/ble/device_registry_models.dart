import 'dart:convert';

import '../rust/api.dart' as frb;
import '../rust/ble.dart' as frb_ble;
import '../rust/frb_generated.dart' show RustLib;

/// Physical IP link class advertised by optional DNS-SD/SRP TXT `net=` (`OD-183`).
enum LanLinkClass { wifi, thread }

/// Parses an optional `net=` DNS-SD/SRP TXT value, ignoring unknown values per RFC 6763.
LanLinkClass? parseLanLinkClass(String? raw) {
  if (raw == null) return null;
  final lower = raw.trim().toLowerCase();
  if (lower == 'wifi') return LanLinkClass.wifi;
  if (lower == 'thread') return LanLinkClass.thread;
  return null;
}

/// Validated LAN display endpoint (`host` non-empty, `port` in `1..65535`).
class LanEndpoint {
  final String host;
  final int port;
  final bool supportsUdp;
  final LanLinkClass? linkClass;

  const LanEndpoint._(
    this.host,
    this.port, {
    this.supportsUdp = false,
    this.linkClass,
  });

  static LanEndpoint? tryParse(
    String rawHost,
    int port, {
    bool supportsUdp = false,
    LanLinkClass? linkClass,
  }) {
    final trimmed = rawHost.trim();
    if (trimmed.isEmpty || port < 1 || port > 65535) {
      return null;
    }
    return LanEndpoint._(
      trimmed,
      port,
      supportsUdp: supportsUdp,
      linkClass: linkClass,
    );
  }

  /// Classifies whether this LAN endpoint is a Thread 6LoWPAN link (`OD-183`),
  /// delegating to the single Rust policy owner (`od_host::route_policy`) when
  /// the native bridge is initialized.
  bool get isThreadLink {
    if (RustLib.instance.initialized) {
      return frb.isLanThreadLink(host: host, linkClass: linkClass?.name);
    }
    return linkClass == LanLinkClass.thread;
  }

  @override
  bool operator ==(Object other) =>
      identical(this, other) ||
      other is LanEndpoint &&
          host == other.host &&
          port == other.port &&
          supportsUdp == other.supportsUdp &&
          linkClass == other.linkClass;

  @override
  int get hashCode => Object.hash(host, port, supportsUdp, linkClass);

  @override
  String toString() => supportsUdp ? '$host:$port (udp)' : '$host:$port';
}

/// Live reachability snapshot for a target's BLE and LAN/Thread/Wi-Fi routes
/// (`OD-183`), projected from `TransportRunner` so UI badges and auto-routing
/// share one single source of truth.
class TransportRouteAvailability {
  const TransportRouteAvailability({
    required this.bleConfigured,
    required this.bleAvailable,
    this.bleRssi,
    this.bleStrongSignal = false,
    this.lanEndpoint,
    bool? lanConfigured,
    required this.lanAvailable,
    this.lanInCooldown = false,
    this.preferredAutoRoute,
    this.pinnedRoute,
  }) : lanConfigured = lanConfigured ?? (lanEndpoint != null || lanAvailable);

  /// Whether this device has a known BLE address / hardware MAC.
  final bool bleConfigured;

  /// Whether the device was heard over BLE within the active observation TTL.
  final bool bleAvailable;

  /// Strongest live BLE RSSI in dBm, if heard over BLE.
  final int? bleRssi;

  /// Whether live BLE RSSI meets the strong-signal threshold (`>= -75 dBm`).
  final bool bleStrongSignal;

  /// Preferred live or remembered LAN/Thread/Wi-Fi endpoint, if any.
  final LanEndpoint? lanEndpoint;

  /// Whether a LAN/Thread/Wi-Fi route is known or configured for this device.
  final bool lanConfigured;

  /// Whether [lanEndpoint] is currently reachable via mDNS/SRP and not in
  /// failure cooldown.
  final bool lanAvailable;

  /// Whether [lanEndpoint] recently failed to connect and is cooling down.
  final bool lanInCooldown;

  /// Which route (`'ble'` or `'lan'`) `TransportRoutePreference.auto` will pick
  /// right now when at least one route is available; `null` if none is live.
  final String? preferredAutoRoute;

  /// Explicit user-selected per-device route override (`'ble'` or `'lan'`), or
  /// `null` when in `Auto` mode (`OD-183`).
  final String? pinnedRoute;

  bool get hasLan => lanConfigured || lanEndpoint != null;
  bool get anyAvailable => bleAvailable || lanAvailable;
  bool get isBlePinned => pinnedRoute == 'ble';
  bool get isLanPinned => pinnedRoute == 'lan';
  bool get isBlePreferred =>
      isBlePinned || (pinnedRoute == null && bleAvailable && preferredAutoRoute == 'ble');
  bool get isLanPreferred =>
      isLanPinned || (pinnedRoute == null && lanAvailable && preferredAutoRoute == 'lan');

  @override
  bool operator ==(Object other) =>
      identical(this, other) ||
      other is TransportRouteAvailability &&
          bleConfigured == other.bleConfigured &&
          bleAvailable == other.bleAvailable &&
          bleRssi == other.bleRssi &&
          bleStrongSignal == other.bleStrongSignal &&
          lanEndpoint == other.lanEndpoint &&
          lanConfigured == other.lanConfigured &&
          lanAvailable == other.lanAvailable &&
          lanInCooldown == other.lanInCooldown &&
          preferredAutoRoute == other.preferredAutoRoute &&
          pinnedRoute == other.pinnedRoute;

  @override
  int get hashCode => Object.hash(
    bleConfigured,
    bleAvailable,
    bleRssi,
    bleStrongSignal,
    lanEndpoint,
    lanConfigured,
    lanAvailable,
    lanInCooldown,
    preferredAutoRoute,
    pinnedRoute,
  );
}

/// Durable storage status distinguished explicitly by [DeviceRegistry].
enum DeviceStoreStatus {
  /// No persisted data exists yet (fresh install).
  absent,

  /// Valid persisted state was loaded or committed.
  ok,

  /// Intentionally non-durable session-only storage (e.g. web or test host without channel).
  sessionOnly,

  /// Stored bytes could not be decoded as a valid registry document.
  /// Original bytes are preserved; never overwritten with empty state.
  corrupted,

  /// Stored document uses a newer schema version than this client understands.
  /// Original bytes are preserved; never overwritten with empty state.
  unsupportedSchema,

  /// Platform storage access was denied.
  denied,

  /// Transient or I/O storage failure (retryable).
  ioError,
}

/// High-level storage durability mode exposed to Studio UI and callers.
enum RegistryStorageMode {
  durable,
  sessionOnly,
  repairRequired,
}

/// Typed error codes for registry operations.
enum RegistryErrorCode {
  storageDenied,
  ioFailure,
  corruptedData,
  unsupportedSchema,
  staleGeneration,
  notFound,
  readOnly,
  invalidInput,
  conflict,
  concurrencyExhausted,
}

/// Typed registry error surfaced to callers instead of silently swallowing failures.
class RegistryError implements Exception {
  const RegistryError({
    required this.code,
    required this.message,
    this.retryable = false,
  });

  final RegistryErrorCode code;
  final String message;
  final bool retryable;

  @override
  String toString() => 'RegistryError(${code.name}, retryable=$retryable): $message';
}

/// Transport route kind for observations and OD-149 candidate export.
enum RegistryRouteKind {
  ble,
  lan,
  manualLan,
  remoteProxy,
}

/// Ephemeral discovery observation kept separate from remembered membership.
class DiscoveryObservation {
  const DiscoveryObservation({
    required this.deviceKey,
    required this.source,
    required this.observedAt,
    required this.expiresAt,
    this.scanGeneration,
    this.localName,
    this.rssi,
    this.hasMsd = false,
    this.batteryMv,
    this.temperatureC,
    this.lanEndpoint,
    this.hardwareId,
  });

  final String deviceKey;
  final RegistryRouteKind source;
  final DateTime observedAt;
  final DateTime expiresAt;
  final BigInt? scanGeneration;
  final String? localName;
  final int? rssi;
  final bool hasMsd;
  final int? batteryMv;
  final int? temperatureC;
  final LanEndpoint? lanEndpoint;
  final String? hardwareId;

  bool isExpiredAt(DateTime now) => !now.isBefore(expiresAt);

  frb_ble.DiscoveredDisplay toDiscoveredTag() {
    return frb_ble.DiscoveredDisplay(
      deviceKey: deviceKey,
      scanGeneration: scanGeneration ?? BigInt.zero,
      localName: localName,
      rssi: rssi,
      hasMsd: hasMsd,
      batteryMv: batteryMv,
      temperatureC: temperatureC,
    );
  }
}

/// Verified route binding associated with a remembered canonical target.
class VerifiedRouteBinding {
  const VerifiedRouteBinding({
    required this.kind,
    required this.address,
    this.lanEndpoint,
  });

  final RegistryRouteKind kind;
  final String address;
  final LanEndpoint? lanEndpoint;

  Map<String, dynamic> toJson() => <String, dynamic>{
    'kind': kind.name,
    'address': address,
    if (lanEndpoint != null) ...{
      'lanHost': lanEndpoint!.host,
      'lanPort': lanEndpoint!.port,
      if (lanEndpoint!.supportsUdp) 'lanSupportsUdp': true,
      if (lanEndpoint!.linkClass != null)
        'lanLinkClass': lanEndpoint!.linkClass!.name,
    },
  };

  static VerifiedRouteBinding? fromJson(Object? raw) {
    if (raw is! Map<String, dynamic>) return null;
    final kindStr = raw['kind'] as String?;
    final address = raw['address'] as String?;
    if (kindStr == null || address == null || address.isEmpty) return null;
    final kind = RegistryRouteKind.values.where((k) => k.name == kindStr).firstOrNull;
    if (kind == null) return null;
    LanEndpoint? endpoint;
    final host = raw['lanHost'] as String?;
    final port = (raw['lanPort'] as num?)?.toInt();
    if (host != null && port != null) {
      endpoint = LanEndpoint.tryParse(
        host,
        port,
        supportsUdp: raw['lanSupportsUdp'] == true,
        linkClass: parseLanLinkClass(raw['lanLinkClass'] as String?),
      );
    }
    return VerifiedRouteBinding(
      kind: kind,
      address: address,
      lanEndpoint: endpoint,
    );
  }

  @override
  bool operator ==(Object other) =>
      identical(this, other) ||
      other is VerifiedRouteBinding &&
          kind == other.kind &&
          address == other.address &&
          lanEndpoint == other.lanEndpoint;

  @override
  int get hashCode => Object.hash(kind, address, lanEndpoint);
}

/// Route candidate exported by [DeviceRegistry] for OD-149 / OD-30 admission.
/// The registry never chooses the transport; it supplies verified and observed candidates.
class RouteCandidate {
  const RouteCandidate({
    required this.kind,
    required this.address,
    required this.verified,
    required this.reachable,
    this.lanEndpoint,
    this.lastSeenAt,
    this.rssi,
  });

  final RegistryRouteKind kind;
  final String address;
  final bool verified;
  final bool reachable;
  final LanEndpoint? lanEndpoint;
  final DateTime? lastSeenAt;
  final int? rssi;

  @override
  bool operator ==(Object other) =>
      identical(this, other) ||
      other is RouteCandidate &&
          kind == other.kind &&
          address == other.address &&
          verified == other.verified &&
          reachable == other.reachable &&
          lanEndpoint == other.lanEndpoint &&
          lastSeenAt == other.lastSeenAt &&
          rssi == other.rssi;

  @override
  int get hashCode => Object.hash(
    kind,
    address,
    verified,
    reachable,
    lanEndpoint,
    lastSeenAt,
    rssi,
  );
}

/// Resolution outcome for a logical target lookup (used by OD-149 and mirror rules).
enum TargetResolutionStatus {
  /// Uniquely resolved to a remembered canonical target (even if currently offline).
  resolved,

  /// Key matched a transient observation only (not remembered).
  transientOnly,

  /// Target does not exist or was forgotten.
  missing,

  /// Lookup key matches multiple targets; automatic delivery must block.
  ambiguous,

  /// Target has an unresolved identity/preference conflict; automatic delivery must block.
  conflicted,
}

/// Stable target resolution exported for OD-149 transport admission and scheduled rules.
class TargetResolution {
  const TargetResolution({
    required this.status,
    required this.requestedKey,
    this.targetId,
    this.membershipGeneration = 0,
    this.profileRevision = 0,
    this.bindingRevision = 0,
    this.hardwareId,
    this.routes = const [],
    this.cachedConfig,
    this.conflictReason,
  });

  final TargetResolutionStatus status;
  final String requestedKey;
  final String? targetId;
  final int membershipGeneration;
  final int profileRevision;
  final int bindingRevision;
  final String? hardwareId;
  final List<RouteCandidate> routes;
  final frb_ble.ProbedDisplayConfig? cachedConfig;
  final String? conflictReason;

  bool get isDeliverable => status == TargetResolutionStatus.resolved;
}

/// Durable remembered tag record owned by [DeviceRegistry].
class RememberedTarget {
  const RememberedTarget({
    required this.targetId,
    required this.legacyDeviceKey,
    required this.membershipGeneration,
    this.profileRevision = 0,
    this.bindingRevision = 0,
    this.hardwareId,
    this.verifiedAliases = const [],
    this.verifiedRoutes = const [],
    this.claimed = false,
    this.ignored = false,
    this.userLabel,
    this.observedLocalName,
    this.hasMsd = false,
    this.batteryMv,
    this.temperatureC,
    this.manualLanEndpoint,
    this.cachedConfig,
    this.identityConflict = false,
    this.conflictReason,
    this.extraFields = const {},
    this.configExtraFields = const {},
  });

  /// Stable canonical identifier (defaults to [legacyDeviceKey] until verified alias consolidation).
  final String targetId;

  /// Original pre-migration `deviceKey` retained losslessly for existing rules and selections.
  final String legacyDeviceKey;

  /// Monotonically allocated generation assigned on explicit addition; never reused after forget.
  final int membershipGeneration;

  /// Monotonically bumped when cached display profile changes.
  final int profileRevision;

  /// Monotonically bumped when verified aliases or route bindings change.
  final int bindingRevision;

  /// Verified canonical hardware identifier (e.g. `mac:...`, `serial:...`, `ident:...`).
  final String? hardwareId;

  /// Verified legacy/route keys that resolve to this canonical target.
  final List<String> verifiedAliases;

  /// Verified route bindings (e.g. BLE address + LAN endpoint for the same physical tag).
  final List<VerifiedRouteBinding> verifiedRoutes;

  final bool claimed;
  final bool ignored;

  /// User-assigned rename label. Probes can never overwrite this.
  final String? userLabel;

  /// Last observed advertisement/discovery name.
  final String? observedLocalName;

  final bool hasMsd;
  final int? batteryMv;
  final int? temperatureC;

  /// Manually configured LAN endpoint preference (does not imply the tag is currently online).
  final LanEndpoint? manualLanEndpoint;

  final frb_ble.ProbedDisplayConfig? cachedConfig;

  /// Set when verified hardware evidence collides with conflicting user preferences.
  final bool identityConflict;
  final String? conflictReason;

  /// Preserved unknown JSON fields on the device record for forward/custom compatibility.
  final Map<String, dynamic> extraFields;

  /// Preserved unknown JSON fields on the nested `config` record.
  final Map<String, dynamic> configExtraFields;

  /// Display name shown in UI projections: user rename wins over observed name.
  String? get effectiveName =>
      (userLabel != null && userLabel!.isNotEmpty) ? userLabel : observedLocalName;

  bool matchesKey(String key) {
    if (key == targetId || key == legacyDeviceKey) return true;
    if (verifiedAliases.contains(key)) return true;
    for (final route in verifiedRoutes) {
      if (route.address == key) return true;
    }
    return false;
  }

  RememberedTarget copyWith({
    String? targetId,
    String? legacyDeviceKey,
    int? membershipGeneration,
    int? profileRevision,
    int? bindingRevision,
    Object? hardwareId = _sentinel,
    List<String>? verifiedAliases,
    List<VerifiedRouteBinding>? verifiedRoutes,
    bool? claimed,
    bool? ignored,
    Object? userLabel = _sentinel,
    Object? observedLocalName = _sentinel,
    bool? hasMsd,
    Object? batteryMv = _sentinel,
    Object? temperatureC = _sentinel,
    Object? manualLanEndpoint = _sentinel,
    Object? cachedConfig = _sentinel,
    bool? identityConflict,
    Object? conflictReason = _sentinel,
    Map<String, dynamic>? extraFields,
    Map<String, dynamic>? configExtraFields,
  }) {
    return RememberedTarget(
      targetId: targetId ?? this.targetId,
      legacyDeviceKey: legacyDeviceKey ?? this.legacyDeviceKey,
      membershipGeneration: membershipGeneration ?? this.membershipGeneration,
      profileRevision: profileRevision ?? this.profileRevision,
      bindingRevision: bindingRevision ?? this.bindingRevision,
      hardwareId: identical(hardwareId, _sentinel)
          ? this.hardwareId
          : hardwareId as String?,
      verifiedAliases: verifiedAliases ?? this.verifiedAliases,
      verifiedRoutes: verifiedRoutes ?? this.verifiedRoutes,
      claimed: claimed ?? this.claimed,
      ignored: ignored ?? this.ignored,
      userLabel: identical(userLabel, _sentinel)
          ? this.userLabel
          : userLabel as String?,
      observedLocalName: identical(observedLocalName, _sentinel)
          ? this.observedLocalName
          : observedLocalName as String?,
      hasMsd: hasMsd ?? this.hasMsd,
      batteryMv: identical(batteryMv, _sentinel)
          ? this.batteryMv
          : batteryMv as int?,
      temperatureC: identical(temperatureC, _sentinel)
          ? this.temperatureC
          : temperatureC as int?,
      manualLanEndpoint: identical(manualLanEndpoint, _sentinel)
          ? this.manualLanEndpoint
          : manualLanEndpoint as LanEndpoint?,
      cachedConfig: identical(cachedConfig, _sentinel)
          ? this.cachedConfig
          : cachedConfig as frb_ble.ProbedDisplayConfig?,
      identityConflict: identityConflict ?? this.identityConflict,
      conflictReason: identical(conflictReason, _sentinel)
          ? this.conflictReason
          : conflictReason as String?,
      extraFields: extraFields ?? this.extraFields,
      configExtraFields: configExtraFields ?? this.configExtraFields,
    );
  }
}

const Object _sentinel = Object();

/// Committed durable snapshot of the [DeviceRegistry].
class DeviceRegistrySnapshot {
  const DeviceRegistrySnapshot({
    this.schemaVersion = DeviceRegistryCodec.currentSchemaVersion,
    this.revision = 0,
    this.nextMembershipGeneration = 1,
    this.targets = const [],
    this.extraRootFields = const {},
  });

  final int schemaVersion;
  final int revision;
  final int nextMembershipGeneration;
  final List<RememberedTarget> targets;
  final Map<String, dynamic> extraRootFields;

  static const empty = DeviceRegistrySnapshot();
}

/// Result of decoding a persisted JSON string via [DeviceRegistryCodec].
class DeviceRegistryDecodeResult {
  const DeviceRegistryDecodeResult({
    required this.status,
    this.snapshot,
    this.wasLegacySchema = false,
    this.errorMessage,
  });

  final DeviceStoreStatus status;
  final DeviceRegistrySnapshot? snapshot;
  final bool wasLegacySchema;
  final String? errorMessage;

  bool get isValid =>
      status == DeviceStoreStatus.ok || status == DeviceStoreStatus.absent;
}

/// Key-scoped commands applied through [DeviceRegistry].
sealed class RegistryCommand {
  const RegistryCommand();
}

class ClaimTargetCommand extends RegistryCommand {
  const ClaimTargetCommand({
    required this.deviceKey,
    this.observedLocalName,
    this.hasMsd,
    this.batteryMv,
    this.temperatureC,
    this.manualLanEndpoint,
    this.hardwareId,
  });

  final String deviceKey;
  final String? observedLocalName;
  final bool? hasMsd;
  final int? batteryMv;
  final int? temperatureC;
  final LanEndpoint? manualLanEndpoint;
  final String? hardwareId;
}

class IgnoreTargetCommand extends RegistryCommand {
  const IgnoreTargetCommand({
    required this.deviceKey,
    this.observedLocalName,
    this.hasMsd,
    this.batteryMv,
    this.temperatureC,
    this.manualLanEndpoint,
  });

  final String deviceKey;
  final String? observedLocalName;
  final bool? hasMsd;
  final int? batteryMv;
  final int? temperatureC;
  final LanEndpoint? manualLanEndpoint;
}

class RestoreIgnoredTargetCommand extends RegistryCommand {
  const RestoreIgnoredTargetCommand({required this.deviceKey});
  final String deviceKey;
}

class ForgetTargetCommand extends RegistryCommand {
  const ForgetTargetCommand({required this.deviceKey});
  final String deviceKey;
}

class RenameTargetCommand extends RegistryCommand {
  const RenameTargetCommand({
    required this.deviceKey,
    required this.label,
  });

  final String deviceKey;
  final String? label;
}

class SetManualLanEndpointCommand extends RegistryCommand {
  const SetManualLanEndpointCommand({
    required this.endpoint,
    this.name,
  });

  final LanEndpoint endpoint;
  final String? name;
}

/// Metadata-only command submitted by a probe or upload completion.
/// Cannot create membership, overwrite [RememberedTarget.userLabel], or mutate
/// `claimed` / `ignored` state. Rejected if [expectedMembershipGeneration] does
/// not match the current remembered record.
class ApplyProbeMetadataCommand extends RegistryCommand {
  const ApplyProbeMetadataCommand({
    required this.deviceKey,
    required this.expectedMembershipGeneration,
    required this.config,
    this.expectedProfileRevision,
    this.hardwareId,
    this.observedRoute,
  });

  final String deviceKey;
  final int expectedMembershipGeneration;
  final frb_ble.ProbedDisplayConfig config;
  final int? expectedProfileRevision;
  final String? hardwareId;
  final VerifiedRouteBinding? observedRoute;
}

/// Associates verified host identity/alias evidence with a target.
/// Reconciles compatible targets or flags a preference conflict without
/// silently overwriting user choices.
class RecordVerifiedAliasCommand extends RegistryCommand {
  const RecordVerifiedAliasCommand({
    required this.deviceKey,
    required this.hardwareId,
    this.route,
  });

  final String deviceKey;
  final String hardwareId;
  final VerifiedRouteBinding? route;
}

/// Outcome of executing a [RegistryCommand].
class RegistryMutationResult {
  const RegistryMutationResult({
    required this.committed,
    required this.revision,
    this.targetId,
    this.membershipGeneration,
    this.profileRevision,
    this.rejectedReason,
    this.error,
  });

  final bool committed;
  final int revision;
  final String? targetId;
  final int? membershipGeneration;
  final int? profileRevision;
  final String? rejectedReason;
  final RegistryError? error;

  bool get isOk => error == null && rejectedReason == null;
}

/// Lossless JSON codec supporting both legacy v1 (`claimed`/`ignored`/`devices`)
/// and versioned v2 (`schemaVersion`, `revision`, `nextMembershipGeneration`, `targets`).
class DeviceRegistryCodec {
  static const int currentSchemaVersion = 2;

  static const Set<String> _knownRootKeys = {
    'schemaVersion',
    'revision',
    'nextMembershipGeneration',
    'claimed',
    'ignored',
    'devices',
    'targets',
  };

  static const Set<String> _knownDeviceKeys = {
    'targetId',
    'deviceKey',
    'legacyDeviceKey',
    'membershipGeneration',
    'profileRevision',
    'bindingRevision',
    'hardwareId',
    'verifiedAliases',
    'verifiedRoutes',
    'claimed',
    'ignored',
    'userLabel',
    'localName',
    'hasMsd',
    'batteryMv',
    'temperatureC',
    'lanHost',
    'lanPort',
    'config',
    'identityConflict',
    'conflictReason',
  };

  static const Set<String> _knownConfigKeys = {
    'configReadOk',
    'panelWidth',
    'panelHeight',
    'colorSchemeWire',
    'hasCalibration',
    'friendlyName',
    'modelName',
    'manufacturerName',
    'deviceLocation',
    'activeWidthMm',
    'activeHeightMm',
    'screenDiagonalTenthsInch',
    'displayCount',
    'driveModes',
  };

  static DeviceRegistryDecodeResult decode(String? raw) {
    if (raw == null || raw.isEmpty) {
      return const DeviceRegistryDecodeResult(
        status: DeviceStoreStatus.absent,
        snapshot: DeviceRegistrySnapshot.empty,
      );
    }

    final Object? decoded;
    try {
      decoded = jsonDecode(raw);
    } catch (err) {
      return DeviceRegistryDecodeResult(
        status: DeviceStoreStatus.corrupted,
        errorMessage: 'Malformed JSON: $err',
      );
    }

    if (decoded is! Map<String, dynamic>) {
      return const DeviceRegistryDecodeResult(
        status: DeviceStoreStatus.corrupted,
        errorMessage: 'Root payload is not a JSON object',
      );
    }

    final rawVersion = decoded['schemaVersion'];
    if (rawVersion != null) {
      if (rawVersion is! int || rawVersion < 1) {
        return const DeviceRegistryDecodeResult(
          status: DeviceStoreStatus.corrupted,
          errorMessage: 'Invalid schemaVersion field',
        );
      }
      if (rawVersion > currentSchemaVersion) {
        return DeviceRegistryDecodeResult(
          status: DeviceStoreStatus.unsupportedSchema,
          errorMessage:
              'Unsupported registry schemaVersion $rawVersion (max supported: $currentSchemaVersion)',
        );
      }
      if (rawVersion == currentSchemaVersion) {
        return _decodeV2(decoded);
      }
    }

    // Legacy v1 format: { claimed: [...], ignored: [...], devices: [...] }
    return _decodeLegacyV1(decoded);
  }

  static DeviceRegistryDecodeResult _decodeV2(Map<String, dynamic> decoded) {
    final revision = decoded['revision'];
    final nextGen = decoded['nextMembershipGeneration'];
    final targetsRaw = decoded['targets'];
    if (revision is! int ||
        revision < 0 ||
        nextGen is! int ||
        nextGen < 1 ||
        targetsRaw is! List) {
      return const DeviceRegistryDecodeResult(
        status: DeviceStoreStatus.corrupted,
        errorMessage: 'Invalid v2 registry header or targets list',
      );
    }

    final extraRoot = <String, dynamic>{
      for (final e in decoded.entries)
        if (!_knownRootKeys.contains(e.key)) e.key: e.value,
    };

    final targets = <RememberedTarget>[];
    var maxSeenGen = 0;
    for (final item in targetsRaw) {
      if (item is! Map<String, dynamic>) {
        return const DeviceRegistryDecodeResult(
          status: DeviceStoreStatus.corrupted,
          errorMessage: 'Target entry is not an object',
        );
      }
      final targetId = item['targetId'] as String?;
      final legacyKey =
          (item['legacyDeviceKey'] as String?) ?? (item['deviceKey'] as String?) ?? targetId;
      final memGen = item['membershipGeneration'];
      if (targetId == null ||
          targetId.isEmpty ||
          legacyKey == null ||
          legacyKey.isEmpty ||
          memGen is! int ||
          memGen < 1) {
        return const DeviceRegistryDecodeResult(
          status: DeviceStoreStatus.corrupted,
          errorMessage: 'Target entry missing required identity or generation',
        );
      }
      if (memGen > maxSeenGen) maxSeenGen = memGen;

      final aliases = <String>[];
      final rawAliases = item['verifiedAliases'];
      if (rawAliases is List) {
        for (final a in rawAliases) {
          if (a is String && a.isNotEmpty && !aliases.contains(a)) {
            aliases.add(a);
          }
        }
      }

      final routes = <VerifiedRouteBinding>[];
      final rawRoutes = item['verifiedRoutes'];
      if (rawRoutes is List) {
        for (final r in rawRoutes) {
          final parsed = VerifiedRouteBinding.fromJson(r);
          if (parsed != null && !routes.contains(parsed)) {
            routes.add(parsed);
          }
        }
      }

      LanEndpoint? manualLan;
      final lanHost = item['lanHost'] as String?;
      final lanPort = (item['lanPort'] as num?)?.toInt();
      if (lanHost != null && lanPort != null) {
        manualLan = LanEndpoint.tryParse(lanHost, lanPort);
      }

      final cfgResult = _decodeConfig(legacyKey, item['config']);
      final extraDevice = <String, dynamic>{
        for (final e in item.entries)
          if (!_knownDeviceKeys.contains(e.key)) e.key: e.value,
      };

      targets.add(
        RememberedTarget(
          targetId: targetId,
          legacyDeviceKey: legacyKey,
          membershipGeneration: memGen,
          profileRevision: (item['profileRevision'] as num?)?.toInt() ?? 0,
          bindingRevision: (item['bindingRevision'] as num?)?.toInt() ?? 0,
          hardwareId: item['hardwareId'] as String?,
          verifiedAliases: List.unmodifiable(aliases),
          verifiedRoutes: List.unmodifiable(routes),
          claimed: item['claimed'] as bool? ?? false,
          ignored: item['ignored'] as bool? ?? false,
          userLabel: item['userLabel'] as String?,
          observedLocalName: item['localName'] as String?,
          hasMsd: item['hasMsd'] as bool? ?? false,
          batteryMv: (item['batteryMv'] as num?)?.toInt(),
          temperatureC: (item['temperatureC'] as num?)?.toInt(),
          manualLanEndpoint: manualLan,
          cachedConfig: cfgResult.$1,
          identityConflict: item['identityConflict'] as bool? ?? false,
          conflictReason: item['conflictReason'] as String?,
          extraFields: Map.unmodifiable(extraDevice),
          configExtraFields: Map.unmodifiable(cfgResult.$2),
        ),
      );
    }

    final safeNextGen = nextGen > maxSeenGen ? nextGen : maxSeenGen + 1;
    return DeviceRegistryDecodeResult(
      status: DeviceStoreStatus.ok,
      snapshot: DeviceRegistrySnapshot(
        schemaVersion: currentSchemaVersion,
        revision: revision,
        nextMembershipGeneration: safeNextGen,
        targets: List.unmodifiable(targets),
        extraRootFields: Map.unmodifiable(extraRoot),
      ),
    );
  }

  static DeviceRegistryDecodeResult _decodeLegacyV1(Map<String, dynamic> decoded) {
    final claimedRaw = decoded['claimed'];
    final ignoredRaw = decoded['ignored'];
    final devicesRaw = decoded['devices'];

    if ((claimedRaw != null && claimedRaw is! List) ||
        (ignoredRaw != null && ignoredRaw is! List) ||
        (devicesRaw != null && devicesRaw is! List)) {
      return const DeviceRegistryDecodeResult(
        status: DeviceStoreStatus.corrupted,
        errorMessage: 'Legacy v1 fields have invalid types',
      );
    }

    // Must look like a v1 payload if any keys are present and none are recognized.
    if (claimedRaw == null && ignoredRaw == null && devicesRaw == null) {
      if (decoded.isEmpty) {
        return const DeviceRegistryDecodeResult(
          status: DeviceStoreStatus.ok,
          snapshot: DeviceRegistrySnapshot.empty,
          wasLegacySchema: true,
        );
      }
      return const DeviceRegistryDecodeResult(
        status: DeviceStoreStatus.corrupted,
        errorMessage: 'Unrecognized registry payload structure',
      );
    }

    final claimed = <String>{};
    if (claimedRaw is List) {
      for (final k in claimedRaw) {
        if (k is String && k.isNotEmpty) claimed.add(k);
      }
    }
    final ignored = <String>{};
    if (ignoredRaw is List) {
      for (final k in ignoredRaw) {
        if (k is String && k.isNotEmpty) ignored.add(k);
      }
    }

    final extraRoot = <String, dynamic>{
      for (final e in decoded.entries)
        if (!_knownRootKeys.contains(e.key)) e.key: e.value,
    };

    final targetsByKey = <String, RememberedTarget>{};
    var nextGen = 1;

    if (devicesRaw is List) {
      for (final item in devicesRaw) {
        if (item is! Map<String, dynamic>) continue;
        final key = item['deviceKey'] as String?;
        if (key == null || key.isEmpty) continue;
        if (targetsByKey.containsKey(key)) continue;

        LanEndpoint? manualLan;
        final lanHost = item['lanHost'] as String?;
        final lanPort = (item['lanPort'] as num?)?.toInt();
        if (lanHost != null && lanPort != null) {
          manualLan = LanEndpoint.tryParse(lanHost, lanPort);
        }

        final cfgResult = _decodeConfig(key, item['config']);
        final extraDevice = <String, dynamic>{
          for (final e in item.entries)
            if (!_knownDeviceKeys.contains(e.key)) e.key: e.value,
        };

        final gen = nextGen++;
        targetsByKey[key] = RememberedTarget(
          targetId: key,
          legacyDeviceKey: key,
          membershipGeneration: gen,
          profileRevision: cfgResult.$1 != null ? 1 : 0,
          bindingRevision: 1,
          claimed: claimed.contains(key),
          ignored: ignored.contains(key),
          observedLocalName: item['localName'] as String?,
          hasMsd: item['hasMsd'] as bool? ?? false,
          batteryMv: (item['batteryMv'] as num?)?.toInt(),
          temperatureC: (item['temperatureC'] as num?)?.toInt(),
          manualLanEndpoint: manualLan,
          cachedConfig: cfgResult.$1,
          extraFields: Map.unmodifiable(extraDevice),
          configExtraFields: Map.unmodifiable(cfgResult.$2),
        );
      }
    }

    // Preserve any claimed/ignored keys that had no corresponding device entry.
    for (final key in {...claimed, ...ignored}) {
      if (targetsByKey.containsKey(key)) continue;
      final gen = nextGen++;
      targetsByKey[key] = RememberedTarget(
        targetId: key,
        legacyDeviceKey: key,
        membershipGeneration: gen,
        bindingRevision: 1,
        claimed: claimed.contains(key),
        ignored: ignored.contains(key),
      );
    }

    return DeviceRegistryDecodeResult(
      status: DeviceStoreStatus.ok,
      wasLegacySchema: true,
      snapshot: DeviceRegistrySnapshot(
        schemaVersion: currentSchemaVersion,
        revision: 0,
        nextMembershipGeneration: nextGen,
        targets: List.unmodifiable(targetsByKey.values),
        extraRootFields: Map.unmodifiable(extraRoot),
      ),
    );
  }

  static (frb_ble.ProbedDisplayConfig?, Map<String, dynamic>) _decodeConfig(
    String deviceKey,
    Object? rawCfg,
  ) {
    if (rawCfg is! Map<String, dynamic>) {
      return (null, const {});
    }
    final pw = (rawCfg['panelWidth'] as num?)?.toInt() ?? 0;
    final ph = (rawCfg['panelHeight'] as num?)?.toInt() ?? 0;
    if (pw <= 0 || ph <= 0) {
      return (null, const {});
    }
    final modesJson = rawCfg['driveModes'];
    final modes = <frb_ble.DisplayDriveMode>[];
    if (modesJson is List) {
      for (final m in modesJson) {
        if (m is! Map<String, dynamic>) continue;
        modes.add(
          frb_ble.DisplayDriveMode(
            modeIndex: (m['modeIndex'] as num?)?.toInt() ?? 0,
            colorSchemeWire: (m['colorSchemeWire'] as num?)?.toInt() ?? 0,
            passes: (m['passes'] as num?)?.toInt() ?? 1,
            supported: m['supported'] as bool? ?? true,
            name: m['name'] as String? ?? '',
          ),
        );
      }
    }
    final extraCfg = <String, dynamic>{
      for (final e in rawCfg.entries)
        if (!_knownConfigKeys.contains(e.key)) e.key: e.value,
    };
    final cfg = frb_ble.ProbedDisplayConfig(
      deviceKey: deviceKey,
      configReadOk: rawCfg['configReadOk'] as bool? ?? true,
      panelWidth: pw,
      panelHeight: ph,
      colorSchemeWire: (rawCfg['colorSchemeWire'] as num?)?.toInt() ?? 0,
      hasCalibration: rawCfg['hasCalibration'] as bool? ?? false,
      driveModes: List.unmodifiable(modes),
      friendlyName: rawCfg['friendlyName'] as String?,
      modelName: rawCfg['modelName'] as String?,
      manufacturerName: rawCfg['manufacturerName'] as String?,
      deviceLocation: rawCfg['deviceLocation'] as String?,
      activeWidthMm: (rawCfg['activeWidthMm'] as num?)?.toInt() ?? 0,
      activeHeightMm: (rawCfg['activeHeightMm'] as num?)?.toInt() ?? 0,
      screenDiagonalTenthsInch:
          (rawCfg['screenDiagonalTenthsInch'] as num?)?.toInt() ?? 0,
      displayCount: (rawCfg['displayCount'] as num?)?.toInt() ?? 0,
      capacityEstimatorWire: (rawCfg['capacityEstimatorWire'] as num?)?.toInt(),
      powerModeWire: (rawCfg['powerModeWire'] as num?)?.toInt(),
    );
    return (cfg, extraCfg);
  }

  static String encode(DeviceRegistrySnapshot snapshot) {
    final payload = <String, dynamic>{
      ...snapshot.extraRootFields,
      'schemaVersion': currentSchemaVersion,
      'revision': snapshot.revision,
      'nextMembershipGeneration': snapshot.nextMembershipGeneration,
      'targets': [
        for (final t in snapshot.targets) _encodeTarget(t),
      ],
    };
    return jsonEncode(payload);
  }

  static Map<String, dynamic> _encodeTarget(RememberedTarget t) {
    final map = <String, dynamic>{
      ...t.extraFields,
      'targetId': t.targetId,
      'legacyDeviceKey': t.legacyDeviceKey,
      'deviceKey': t.legacyDeviceKey,
      'membershipGeneration': t.membershipGeneration,
      'profileRevision': t.profileRevision,
      'bindingRevision': t.bindingRevision,
      'claimed': t.claimed,
      'ignored': t.ignored,
      'hasMsd': t.hasMsd,
      if (t.hardwareId != null) 'hardwareId': t.hardwareId,
      if (t.verifiedAliases.isNotEmpty) 'verifiedAliases': t.verifiedAliases,
      if (t.verifiedRoutes.isNotEmpty)
        'verifiedRoutes': [for (final r in t.verifiedRoutes) r.toJson()],
      if (t.userLabel != null) 'userLabel': t.userLabel,
      if (t.observedLocalName != null) 'localName': t.observedLocalName,
      if (t.batteryMv != null) 'batteryMv': t.batteryMv,
      if (t.temperatureC != null) 'temperatureC': t.temperatureC,
      if (t.manualLanEndpoint != null) ...{
        'lanHost': t.manualLanEndpoint!.host,
        'lanPort': t.manualLanEndpoint!.port,
      },
      if (t.identityConflict) 'identityConflict': true,
      if (t.conflictReason != null) 'conflictReason': t.conflictReason,
      if (t.cachedConfig != null)
        'config': _encodeConfig(t.cachedConfig!, t.configExtraFields),
    };
    return map;
  }

  static Map<String, dynamic> _encodeConfig(
    frb_ble.ProbedDisplayConfig cfg,
    Map<String, dynamic> extraFields,
  ) {
    return <String, dynamic>{
      ...extraFields,
      'configReadOk': cfg.configReadOk,
      'panelWidth': cfg.panelWidth,
      'panelHeight': cfg.panelHeight,
      'colorSchemeWire': cfg.colorSchemeWire,
      'hasCalibration': cfg.hasCalibration,
      if (cfg.friendlyName != null) 'friendlyName': cfg.friendlyName,
      if (cfg.modelName != null) 'modelName': cfg.modelName,
      if (cfg.manufacturerName != null) 'manufacturerName': cfg.manufacturerName,
      if (cfg.deviceLocation != null) 'deviceLocation': cfg.deviceLocation,
      'activeWidthMm': cfg.activeWidthMm,
      'activeHeightMm': cfg.activeHeightMm,
      'screenDiagonalTenthsInch': cfg.screenDiagonalTenthsInch,
      'displayCount': cfg.displayCount,
      if (cfg.capacityEstimatorWire != null)
        'capacityEstimatorWire': cfg.capacityEstimatorWire,
      if (cfg.powerModeWire != null) 'powerModeWire': cfg.powerModeWire,
      'driveModes': [
        for (final m in cfg.driveModes)
          <String, dynamic>{
            'modeIndex': m.modeIndex,
            'colorSchemeWire': m.colorSchemeWire,
            'passes': m.passes,
            'supported': m.supported,
            'name': m.name,
          },
      ],
    };
  }
}
