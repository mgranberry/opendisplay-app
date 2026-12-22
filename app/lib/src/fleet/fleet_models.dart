// Pure Dart domain models for OD-50 Fleet Telemetry & FW 3.0 SEC2 Claiming.
//
// Secret-isolation invariant: NONE of these models carry raw key bytes or key
// hex strings. Only redacted slot metadata (slot index, kind, generation,
// timestamps) crosses the Rust <-> Flutter boundary.

import '../ble/device_registry_models.dart' show LanEndpoint, LanLinkClass;

/// Validates a user-supplied device key in any supported format:
/// - 32-char hex (ignoring optional whitespace, colons, and leading `0x`),
/// - 16-byte standard or URL-safe base64 (22 unpadded or 24 padded chars), or
/// - an `opendisplay.org/l/?...` boot QR / claim URL.
///
/// Returns `null` if valid, or a human-readable validation error.
String? validateDeviceKeyHexInput(String raw) {
  final trimmed = raw.trim();
  if (trimmed.isEmpty) {
    return 'Enter a 32-character hex key, 16-byte base64 key, or opendisplay.org/l/?... URL.';
  }

  // 1. opendisplay.org/l/?... URL.
  if (trimmed.toLowerCase().contains('opendisplay.org/l/')) {
    final qIdx = trimmed.indexOf('?');
    if (qIdx < 0) {
      return 'Invalid opendisplay.org/l/ URL: missing ? query payload.';
    }
    var query = trimmed.substring(qIdx + 1);
    final hashIdx = query.indexOf('#');
    if (hashIdx >= 0) {
      query = query.substring(0, hashIdx);
    }
    query = query.trim();
    if (query.isEmpty) {
      return 'Invalid opendisplay.org/l/ URL: empty query payload.';
    }
    final parts = query.split('&');
    if (parts.any((p) => p.toLowerCase().startsWith('f='))) {
      return 'Setup URL (f=1) does not contain a device key; use Scan & Claim instead.';
    }
    return null;
  }

  // 2. Explicit hex markers (`0x` or colons) -> validate strictly as hex.
  final explicitHex =
      trimmed.startsWith('0x') ||
      trimmed.startsWith('0X') ||
      trimmed.contains(':');
  if (!explicitHex) {
    // 3. Check 16-byte standard/URL-safe base64 (22 unpadded or 24 padded chars).
    final compact = trimmed.replaceAll(RegExp(r'\s+'), '');
    if (compact.length == 22 ||
        (compact.length == 24 && compact.endsWith('=='))) {
      final body = compact.endsWith('==')
          ? compact.substring(0, 22)
          : compact;
      if (RegExp(r'^[A-Za-z0-9+/_-]{22}$').hasMatch(body)) {
        return null;
      }
    }
  }

  // 4. Validate 32-char hex.
  var cleaned = trimmed;
  if (cleaned.startsWith('0x') || cleaned.startsWith('0X')) {
    cleaned = cleaned.substring(2);
  }
  final buf = StringBuffer();
  for (var i = 0; i < cleaned.length; i++) {
    final code = cleaned.codeUnitAt(i);
    // Ignore ASCII whitespace and colons.
    if (code == 0x20 ||
        code == 0x09 ||
        code == 0x0A ||
        code == 0x0D ||
        code == 0x3A) {
      continue;
    }
    final isDigit = code >= 0x30 && code <= 0x39;
    final isUpperHex = code >= 0x41 && code <= 0x46;
    final isLowerHex = code >= 0x61 && code <= 0x66;
    if (!isDigit && !isUpperHex && !isLowerHex) {
      return 'Invalid hex character (use 32-char hex, 16-byte base64, or opendisplay.org/l/?... URL).';
    }
    buf.writeCharCode(code);
  }
  if (buf.length != 32) {
    return 'Key must be 32 hex characters (16 bytes), got ${buf.length}.';
  }
  return null;
}

/// Default staleness threshold for device telemetry observations.
const Duration kDefaultTelemetryStaleThreshold = Duration(minutes: 15);

/// Canonicalizes a route-prefixed or mixed-case device key (`ble:AA:BB:...`,
/// `lan:aa:bb:...`, `proxy:...`) to its physical hardware key so a device
/// remains identifiable across BLE/LAN switches and reconnects.
String canonicalizeFleetHardwareKey(String rawKey) {
  final lower = rawKey.trim().toLowerCase();
  if (lower.startsWith('ble:')) return lower.substring(4);
  if (lower.startsWith('lan:')) return lower.substring(4);
  if (lower.startsWith('proxy:')) return lower.substring(6);
  return lower;
}

/// Persisted claiming state mirrored from `od-host::vault::ClaimState`.
enum FleetClaimState {
  unclaimed,
  claimed,
  locked;

  static FleetClaimState parse(String raw) {
    return switch (raw.trim().toLowerCase()) {
      'claimed' => FleetClaimState.claimed,
      'locked' => FleetClaimState.locked,
      _ => FleetClaimState.unclaimed,
    };
  }

  String get label => switch (this) {
    FleetClaimState.claimed => 'Claimed',
    FleetClaimState.locked => 'Locked',
    FleetClaimState.unclaimed => 'Unclaimed',
  };
}

/// Authentication protocol mirrored from `od-host::vault::AuthProtocol`.
enum FleetAuthProtocol {
  none,
  v1Challenge,
  sec2Ecdh;

  static FleetAuthProtocol parse(String raw) {
    return switch (raw.trim().toLowerCase()) {
      'sec2_ecdh' => FleetAuthProtocol.sec2Ecdh,
      'v1_challenge' => FleetAuthProtocol.v1Challenge,
      _ => FleetAuthProtocol.none,
    };
  }

  String get badgeLabel => switch (this) {
    FleetAuthProtocol.sec2Ecdh => 'FW 3.0 SEC2',
    FleetAuthProtocol.v1Challenge => 'Legacy v1 Auth',
    FleetAuthProtocol.none => 'Open',
  };
}

/// Redacted key-slot status (strictly zero secret key bytes).
class FleetVaultSlot {
  const FleetVaultSlot({
    required this.slot,
    required this.kind,
    required this.generation,
    required this.createdAtMs,
    this.rotatedAtMs,
  });

  final int slot;
  final String kind;
  final int generation;
  final int createdAtMs;
  final int? rotatedAtMs;

  String get slotLabel => switch (slot) {
    0 => 'Primary (Slot 0)',
    1 => 'Secondary (Slot 1)',
    2 => 'Recovery (Slot 2)',
    _ => 'Slot $slot',
  };

  String get kindLabel => switch (kind) {
    'sec2_master' => 'SEC2 Master',
    'sec2_backup' => 'SEC2 Backup',
    'v1_psk' => 'Legacy v1 PSK',
    _ => kind,
  };
}

/// Transport route alias mapped to a canonical hardware key.
class FleetRouteAlias {
  const FleetRouteAlias({
    required this.routeKey,
    required this.routeKind,
    required this.lastSeenMs,
  });

  final String routeKey;
  final String routeKind;
  final int lastSeenMs;
}

/// Per-device protocol and panel compatibility capabilities.
class FleetCompatibility {
  const FleetCompatibility({
    this.firmwareVersion,
    this.fw3Sec2Capable = false,
    this.supportsPipe = false,
    this.supportsCompression = false,
    this.supportsPartial = false,
    this.supportsFastRefresh = false,
    this.panelWidth,
    this.panelHeight,
    this.colorSchemeWire,
  });

  final String? firmwareVersion;
  final bool fw3Sec2Capable;
  final bool supportsPipe;
  final bool supportsCompression;
  final bool supportsPartial;
  final bool supportsFastRefresh;
  final int? panelWidth;
  final int? panelHeight;
  final int? colorSchemeWire;

  String get colorLabel => switch (colorSchemeWire) {
    0 => 'Mono',
    1 => 'BWR',
    2 => 'BWY',
    3 => 'BWRY',
    4 => 'Gray4',
    5 => 'Spectra 6',
    _ => 'E-Paper',
  };

  List<String> get activeBadges {
    final badges = <String>[];
    if (fw3Sec2Capable) {
      badges.add(
        firmwareVersion != null ? 'FW $firmwareVersion · SEC2' : 'FW 3.0 SEC2',
      );
    } else if (firmwareVersion != null && firmwareVersion!.isNotEmpty) {
      badges.add('FW $firmwareVersion');
    }
    if (supportsPipe) badges.add('Pipe');
    if (supportsCompression) badges.add('Zlib');
    if (supportsPartial) badges.add('Partial');
    if (supportsFastRefresh) badges.add('Fast');
    return badges;
  }
}

/// Redacted per-device vault record (strictly zero secret key bytes).
class FleetVaultDevice {
  const FleetVaultDevice({
    required this.hardwareKey,
    this.displayName,
    this.firmwareVersion,
    required this.claimState,
    required this.authProtocol,
    this.sessionTtlMs,
    required this.updatedAtMs,
    this.aliases = const [],
    this.keySlots = const [],
    this.hasCachedConfig = false,
    this.configRevision,
    this.needsRebootAfterWrite = false,
    this.compatibility = const FleetCompatibility(),
  });

  final String hardwareKey;
  final String? displayName;
  final String? firmwareVersion;
  final FleetClaimState claimState;
  final FleetAuthProtocol authProtocol;
  final int? sessionTtlMs;
  final int updatedAtMs;
  final List<FleetRouteAlias> aliases;
  final List<FleetVaultSlot> keySlots;
  final bool hasCachedConfig;
  final int? configRevision;
  final bool needsRebootAfterWrite;
  final FleetCompatibility compatibility;
}

/// Redacted fleet-wide vault summary.
class FleetVaultSnapshot {
  const FleetVaultSnapshot({
    this.vaultInitialized = false,
    this.claimedCount = 0,
    this.lockedCount = 0,
    this.unclaimedCount = 0,
    this.devices = const [],
  });

  final bool vaultInitialized;
  final int claimedCount;
  final int lockedCount;
  final int unclaimedCount;
  final List<FleetVaultDevice> devices;
}

/// Single telemetry observation in a device's bounded chronological history.
class FleetTelemetryPoint {
  const FleetTelemetryPoint({
    required this.timestampMs,
    this.batteryMv,
    this.batteryPercent,
    this.temperatureC,
    this.rssi,
    this.routeKind = 'ble',
  });

  final int timestampMs;
  final int? batteryMv;
  final int? batteryPercent;
  final int? temperatureC;
  final int? rssi;
  final String routeKind;
}

/// Freshness status of a device's telemetry.
enum TelemetryFreshness { fresh, stale, missing }

/// Evaluated telemetry snapshot + staleness metadata for one device.
class FleetTelemetryState {
  const FleetTelemetryState({
    required this.hardwareKey,
    this.latestTimestampMs,
    this.latestBatteryMv,
    this.latestBatteryPercent,
    this.latestTemperatureC,
    this.latestRssi,
    this.samples = const [],
    this.freshness = TelemetryFreshness.missing,
    this.age,
  });

  final String hardwareKey;
  final int? latestTimestampMs;
  final int? latestBatteryMv;
  final int? latestBatteryPercent;
  final int? latestTemperatureC;
  final int? latestRssi;
  final List<FleetTelemetryPoint> samples;
  final TelemetryFreshness freshness;
  final Duration? age;

  bool get isStale => freshness == TelemetryFreshness.stale;
  bool get hasTelemetry => freshness != TelemetryFreshness.missing;

  String get ageLabel {
    final d = age;
    if (d == null) return 'No telemetry yet';
    if (d.inSeconds < 60) return 'Just now';
    if (d.inMinutes < 60) return '${d.inMinutes}m ago';
    if (d.inHours < 24) return '${d.inHours}h ago';
    return '${d.inDays}d ago';
  }
}

/// Evaluates whether the latest telemetry sample is fresh, stale, or missing.
({TelemetryFreshness freshness, Duration? age}) evaluateTelemetryFreshness({
  required int? latestTimestampMs,
  required DateTime now,
  Duration staleThreshold = kDefaultTelemetryStaleThreshold,
}) {
  if (latestTimestampMs == null || latestTimestampMs <= 0) {
    return (freshness: TelemetryFreshness.missing, age: null);
  }
  final nowMs = now.millisecondsSinceEpoch;
  final deltaMs = nowMs > latestTimestampMs ? nowMs - latestTimestampMs : 0;
  final age = Duration(milliseconds: deltaMs);
  final freshness = age >= staleThreshold
      ? TelemetryFreshness.stale
      : TelemetryFreshness.fresh;
  return (freshness: freshness, age: age);
}

/// Terminal or in-flight status of an `Add & Claim New Tag` attempt.
enum FleetClaimPhase { idle, claiming, succeeded, cancelled, rejected, error }

/// Outcome returned from a protected host claim/unclaim/rotate call.
class FleetClaimOutcome {
  const FleetClaimOutcome({
    required this.hardwareKey,
    required this.outcome,
    required this.claimState,
    this.keySlot,
    this.keyGeneration,
    this.needsRebootAfterWrite = false,
    required this.message,
    this.device,
  });

  final String hardwareKey;
  final String outcome;
  final FleetClaimState claimState;
  final int? keySlot;
  final int? keyGeneration;
  final bool needsRebootAfterWrite;
  final String message;
  final FleetVaultDevice? device;
}

/// Observable state of the active or most recent claim flow attempt.
class FleetClaimFlowState {
  const FleetClaimFlowState({
    this.phase = FleetClaimPhase.idle,
    this.targetDeviceKey,
    this.canonicalHardwareKey,
    this.displayName,
    this.activeJobId,
    this.message,
    this.lastOutcome,
  });

  final FleetClaimPhase phase;
  final String? targetDeviceKey;
  final String? canonicalHardwareKey;
  final String? displayName;
  final BigInt? activeJobId;
  final String? message;
  final FleetClaimOutcome? lastOutcome;

  bool get isBusy => phase == FleetClaimPhase.claiming;
}

/// Combined read-only view of one tag in the fleet UI.
class FleetTagEntry {
  const FleetTagEntry({
    required this.deviceKey,
    required this.hardwareKey,
    required this.displayName,
    required this.panelSubtitle,
    required this.connected,
    required this.bleReachable,
    required this.lanReachable,
    required this.isUploading,
    required this.isProbing,
    required this.claimState,
    required this.authProtocol,
    required this.compatibility,
    required this.telemetry,
    this.vaultDevice,
    this.lanEndpoint,
    this.lastStatusText,
  });

  final String deviceKey;
  final String hardwareKey;
  final String displayName;
  final String panelSubtitle;
  final bool connected;
  final bool bleReachable;
  final bool lanReachable;
  final bool isUploading;
  final bool isProbing;
  final FleetClaimState claimState;
  final FleetAuthProtocol authProtocol;
  final FleetCompatibility compatibility;
  final FleetTelemetryState telemetry;
  final FleetVaultDevice? vaultDevice;
  final LanEndpoint? lanEndpoint;
  final String? lastStatusText;

  /// True when the reachable LAN endpoint is a Thread 6LoWPAN link.
  bool get isThreadLink => lanReachable && (lanEndpoint?.isThreadLink ?? false);

  /// True when the reachable LAN endpoint is explicitly advertised as Wi-Fi.
  bool get isWifiLink =>
      lanReachable &&
      !isThreadLink &&
      lanEndpoint?.linkClass == LanLinkClass.wifi;

  /// Human-readable label for the reachable LAN transport (`Thread`, `Wi-Fi`,
  /// or legacy/unknown `LAN`), matching `DisplayStudioCard`.
  String get lanTransportLabel {
    final ep = lanEndpoint;
    if (ep != null && ep.isThreadLink) return 'Thread';
    if (ep != null && ep.linkClass == LanLinkClass.wifi) return 'Wi-Fi';
    return 'LAN';
  }
}
