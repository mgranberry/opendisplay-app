import 'dart:convert';

import '../rust/api.dart' as frb;
import '../rust/ble.dart' as frb_ble;
import '../rust/frb_generated.dart' show RustLib;

/// Physical IP link class advertised by optional DNS-SD/SRP TXT `net=` (`OD-183`).
part 'device_registry_commands.dart';
part 'device_registry_codec.dart';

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
  final LanLinkClass? linkClass;

  const LanEndpoint._(
    this.host,
    this.port, {
    this.linkClass,
  });

  static LanEndpoint? tryParse(
    String rawHost,
    int port, {
    LanLinkClass? linkClass,
  }) {
    final trimmed = rawHost.trim();
    if (trimmed.isEmpty || port < 1 || port > 65535) {
      return null;
    }
    return LanEndpoint._(
      trimmed,
      port,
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
          linkClass == other.linkClass;

  @override
  int get hashCode => Object.hash(host, port, linkClass);

  @override
  String toString() => '$host:$port';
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

