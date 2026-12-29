import '../rust/api.dart' as frb;
import '../rust/fleet.dart' as frb_fleet;
import '../rust/frb_generated.dart' show RustLib;
import 'fleet_models.dart';

/// Abstraction over the protected Rust `od-bridge` vault & telemetry FFI so
/// tests can inject deterministic responses while production uses SQLite.
///
/// Strictly returns ONLY redacted metadata — never secret key bytes.
abstract class FleetVaultBridge {
  bool get isAvailable;

  String canonicalizeTargetId(String raw);
  String? validateKeyInput(String raw);

  BigInt allocateJobId();
  bool cancelJob(BigInt jobId);
  void releaseJobId(BigInt jobId);

  Future<FleetVaultSnapshot> initVault(String storePath);
  Future<FleetVaultSnapshot> fetchVaultSummary();
  Future<FleetVaultDevice?> fetchDeviceVaultSummary(String deviceKey);

  Future<FleetClaimOutcome> claimDeviceSec2({
    required String deviceKey,
    String? displayName,
    String? firmwareVersion,
    required String routeKind,
    int? sessionTtlMs,
    BigInt? jobId,
    required int nowMs,
  });

  Future<FleetClaimOutcome> unclaimDevice({
    required String deviceKey,
    required int nowMs,
  });

  Future<FleetClaimOutcome> forgetLocalKey({
    required String deviceKey,
    required int nowMs,
  });

  Future<FleetClaimOutcome> rotateDeviceKey({
    required String deviceKey,
    required int slot,
    required int nowMs,
  });

  Future<FleetClaimOutcome> markDeviceLocked({
    required String deviceKey,
    String? displayName,
    String? firmwareVersion,
    required String routeKind,
    required int nowMs,
  });

  /// Explicit user-initiated Home Assistant interop export (returns lowercase
  /// 32-char hex string; never cached or logged).
  Future<String> exportDeviceKeyHex({required String hardwareId, int slot = 0});

  /// Explicit user-initiated Home Assistant / CLI hex key import into the
  /// protected SQLite vault; returns only the redacted [FleetVaultDevice].
  Future<FleetVaultDevice> importDeviceKeyHex({
    required String hardwareId,
    int slot = 0,
    required String keyHex,
    String? displayName,
  });

  FleetTelemetryState recordTelemetry({
    required String deviceKey,
    required int timestampMs,
    int? batteryMv,
    int capacityEstimatorWire = 0,
    int? temperatureC,
    int? rssi,
    String routeKind = 'ble',
    required DateTime now,
    Duration staleThreshold = kDefaultTelemetryStaleThreshold,
  });

  List<FleetTelemetryState> listTelemetrySnapshots({
    required DateTime now,
    Duration staleThreshold = kDefaultTelemetryStaleThreshold,
  });
}

/// Callback that executes a live FW 3.0 SEC2 P-256 ECDH claim (`0x0054`/`0x0055`)
/// over a physical tag's active BLE or LAN transport.
typedef LiveSec2ClaimExecutor =
    Future<frb_fleet.FleetClaimActionResult> Function({
      required String deviceKey,
      String? displayName,
      String? firmwareVersion,
      required String routeKind,
      int? sessionTtlMs,
      BigInt? jobId,
      required int nowMs,
    });

/// Live `flutter_rust_bridge` v2 implementation backed by `od-bridge` + `OD-33`
/// SQLite vault.
class RustFleetVaultBridge implements FleetVaultBridge {
  const RustFleetVaultBridge({this.liveClaim});

  final LiveSec2ClaimExecutor? liveClaim;

  @override
  bool get isAvailable => RustLib.instance.initialized;

  @override
  String canonicalizeTargetId(String raw) {
    if (!isAvailable) return raw.trim().toLowerCase();
    return frb.canonicalizePhysicalTargetId(raw: raw);
  }

  @override
  String? validateKeyInput(String raw) {
    if (!isAvailable) {
      return raw.trim().isEmpty ? 'Key input must not be empty.' : null;
    }
    return frb.fleetValidateKeyInput(raw: raw);
  }

  @override
  BigInt allocateJobId() {
    if (!isAvailable) return BigInt.zero;
    return frb.allocateJobId();
  }

  @override
  bool cancelJob(BigInt jobId) {
    if (!isAvailable) return false;
    return frb.cancelUpload(jobId: jobId);
  }

  @override
  void releaseJobId(BigInt jobId) {
    if (!isAvailable) return;
    frb.releaseJobId(jobId: jobId);
  }

  @override
  Future<FleetVaultSnapshot> initVault(String storePath) async {
    if (!isAvailable) return const FleetVaultSnapshot();
    final raw = await frb.fleetVaultInit(storePath: storePath);
    return _mapVaultSnapshot(raw);
  }

  @override
  Future<FleetVaultSnapshot> fetchVaultSummary() async {
    if (!isAvailable) return const FleetVaultSnapshot();
    final raw = await frb.fleetVaultSummary();
    return _mapVaultSnapshot(raw);
  }

  @override
  Future<FleetVaultDevice?> fetchDeviceVaultSummary(String deviceKey) async {
    if (!isAvailable) return null;
    final raw = await frb.fleetDeviceVaultSummary(deviceKey: deviceKey);
    return raw == null ? null : _mapVaultDevice(raw);
  }

  @override
  Future<FleetClaimOutcome> claimDeviceSec2({
    required String deviceKey,
    String? displayName,
    String? firmwareVersion,
    required String routeKind,
    int? sessionTtlMs,
    BigInt? jobId,
    required int nowMs,
  }) async {
    if (!isAvailable) {
      return FleetClaimOutcome(
        hardwareKey: canonicalizeTargetId(deviceKey),
        outcome: 'error',
        claimState: FleetClaimState.unclaimed,
        message: 'Native Rust vault bridge is not initialized.',
      );
    }
    final executor = liveClaim;
    if (executor == null) {
      return FleetClaimOutcome(
        hardwareKey: canonicalizeTargetId(deviceKey),
        outcome: 'error',
        claimState: FleetClaimState.unclaimed,
        message: 'Live SEC2 claim requires an active BLE or LAN transport connection.',
      );
    }
    final raw = await executor(
      deviceKey: deviceKey,
      displayName: displayName,
      firmwareVersion: firmwareVersion,
      routeKind: routeKind,
      sessionTtlMs: sessionTtlMs,
      jobId: jobId,
      nowMs: nowMs,
    );
    return _mapClaimOutcome(raw);
  }

  @override
  Future<FleetClaimOutcome> unclaimDevice({
    required String deviceKey,
    required int nowMs,
  }) async {
    if (!isAvailable) {
      return FleetClaimOutcome(
        hardwareKey: canonicalizeTargetId(deviceKey),
        outcome: 'error',
        claimState: FleetClaimState.unclaimed,
        message: 'Native Rust vault bridge is not initialized.',
      );
    }
    final raw = await frb.fleetUnclaimDevice(
      deviceKey: deviceKey,
      nowMs: BigInt.from(nowMs),
    );
    return _mapClaimOutcome(raw);
  }

  @override
  Future<FleetClaimOutcome> forgetLocalKey({
    required String deviceKey,
    required int nowMs,
  }) async {
    if (!isAvailable) {
      return FleetClaimOutcome(
        hardwareKey: canonicalizeTargetId(deviceKey),
        outcome: 'error',
        claimState: FleetClaimState.unclaimed,
        message: 'Native Rust vault bridge is not initialized.',
      );
    }
    final raw = await frb.fleetForgetLocalKey(
      deviceKey: deviceKey,
      nowMs: BigInt.from(nowMs),
    );
    return _mapClaimOutcome(raw);
  }

  @override
  Future<FleetClaimOutcome> rotateDeviceKey({
    required String deviceKey,
    required int slot,
    required int nowMs,
  }) async {
    if (!isAvailable) {
      return FleetClaimOutcome(
        hardwareKey: canonicalizeTargetId(deviceKey),
        outcome: 'error',
        claimState: FleetClaimState.unclaimed,
        message: 'Native Rust vault bridge is not initialized.',
      );
    }
    final raw = await frb.fleetRotateDeviceKey(
      deviceKey: deviceKey,
      slot: slot,
      nowMs: BigInt.from(nowMs),
    );
    return _mapClaimOutcome(raw);
  }

  @override
  Future<FleetClaimOutcome> markDeviceLocked({
    required String deviceKey,
    String? displayName,
    String? firmwareVersion,
    required String routeKind,
    required int nowMs,
  }) async {
    if (!isAvailable) {
      return FleetClaimOutcome(
        hardwareKey: canonicalizeTargetId(deviceKey),
        outcome: 'error',
        claimState: FleetClaimState.locked,
        message: 'Native Rust vault bridge is not initialized.',
      );
    }
    final raw = await frb.fleetMarkDeviceLocked(
      deviceKey: deviceKey,
      displayName: displayName,
      firmwareVersion: firmwareVersion,
      routeKind: routeKind,
      nowMs: BigInt.from(nowMs),
    );
    return _mapClaimOutcome(raw);
  }

  @override
  Future<String> exportDeviceKeyHex({
    required String hardwareId,
    int slot = 0,
  }) async {
    if (!isAvailable) {
      throw StateError('Native Rust vault bridge is not initialized.');
    }
    return frb.fleetExportDeviceKeyHex(hardwareId: hardwareId, slot: slot);
  }

  @override
  Future<FleetVaultDevice> importDeviceKeyHex({
    required String hardwareId,
    int slot = 0,
    required String keyHex,
    String? displayName,
  }) async {
    if (!isAvailable) {
      throw StateError('Native Rust vault bridge is not initialized.');
    }
    final raw = await frb.fleetImportDeviceKeyHex(
      hardwareId: hardwareId,
      slot: slot,
      keyHex: keyHex,
      displayName: displayName,
    );
    return _mapVaultDevice(raw);
  }

  @override
  FleetTelemetryState recordTelemetry({
    required String deviceKey,
    required int timestampMs,
    int? batteryMv,
    int capacityEstimatorWire = 0,
    int? temperatureC,
    int? rssi,
    String routeKind = 'ble',
    required DateTime now,
    Duration staleThreshold = kDefaultTelemetryStaleThreshold,
  }) {
    if (!isAvailable) {
      final hw = canonicalizeTargetId(deviceKey);
      final eval = evaluateTelemetryFreshness(
        latestTimestampMs: timestampMs,
        now: now,
        staleThreshold: staleThreshold,
      );
      return FleetTelemetryState(
        hardwareKey: hw,
        latestTimestampMs: timestampMs,
        latestBatteryMv: batteryMv,
        latestTemperatureC: temperatureC,
        latestRssi: rssi,
        samples: [
          FleetTelemetryPoint(
            timestampMs: timestampMs,
            batteryMv: batteryMv,
            temperatureC: temperatureC,
            rssi: rssi,
            routeKind: routeKind,
          ),
        ],
        freshness: eval.freshness,
        age: eval.age,
      );
    }
    final snap = frb.fleetRecordTelemetry(
      deviceKey: deviceKey,
      timestampMs: BigInt.from(timestampMs),
      batteryMv: batteryMv,
      capacityEstimatorWire: capacityEstimatorWire,
      temperatureC: temperatureC,
      rssi: rssi,
      routeKind: routeKind,
    );
    return _mapTelemetrySnapshot(
      snap,
      now: now,
      staleThreshold: staleThreshold,
    );
  }

  @override
  List<FleetTelemetryState> listTelemetrySnapshots({
    required DateTime now,
    Duration staleThreshold = kDefaultTelemetryStaleThreshold,
  }) {
    if (!isAvailable) return const [];
    return frb
        .fleetTelemetrySnapshots()
        .map(
          (s) => _mapTelemetrySnapshot(
            s,
            now: now,
            staleThreshold: staleThreshold,
          ),
        )
        .toList(growable: false);
  }
}

FleetVaultSnapshot _mapVaultSnapshot(frb_fleet.FleetVaultSummary raw) {
  return FleetVaultSnapshot(
    vaultInitialized: raw.vaultInitialized,
    claimedCount: raw.claimedCount,
    lockedCount: raw.lockedCount,
    unclaimedCount: raw.unclaimedCount,
    devices: raw.devices.map(_mapVaultDevice).toList(growable: false),
  );
}

FleetVaultDevice _mapVaultDevice(frb_fleet.FleetVaultDeviceSummary raw) {
  return FleetVaultDevice(
    hardwareKey: raw.hardwareKey,
    displayName: raw.displayName,
    firmwareVersion: raw.firmwareVersion,
    claimState: FleetClaimState.parse(raw.claimState),
    authProtocol: FleetAuthProtocol.parse(raw.authProtocol),
    sessionTtlMs: raw.sessionTtlMs?.toInt(),
    updatedAtMs: raw.updatedAtMs.toInt(),
    aliases: raw.aliases
        .map(
          (a) => FleetRouteAlias(
            routeKey: a.routeKey,
            routeKind: a.routeKind,
            lastSeenMs: a.lastSeenMs.toInt(),
          ),
        )
        .toList(growable: false),
    keySlots: raw.keySlots
        .map(
          (k) => FleetVaultSlot(
            slot: k.slot,
            kind: k.kind,
            generation: k.generation.toInt(),
            createdAtMs: k.createdAtMs.toInt(),
            rotatedAtMs: k.rotatedAtMs?.toInt(),
          ),
        )
        .toList(growable: false),
    hasCachedConfig: raw.hasCachedConfig,
    configRevision: raw.configRevision?.toInt(),
    needsRebootAfterWrite: raw.needsRebootAfterWrite,
    compatibility: FleetCompatibility(
      firmwareVersion: raw.compatibility.firmwareVersion,
      fw3Sec2Capable: raw.compatibility.fw3Sec2Capable,
      supportsPipe: raw.compatibility.supportsPipe,
      supportsCompression: raw.compatibility.supportsCompression,
      supportsPartial: raw.compatibility.supportsPartial,
      supportsFastRefresh: raw.compatibility.supportsFastRefresh,
      panelWidth: raw.compatibility.panelWidth,
      panelHeight: raw.compatibility.panelHeight,
      colorSchemeWire: raw.compatibility.colorSchemeWire,
    ),
  );
}

FleetClaimOutcome _mapClaimOutcome(frb_fleet.FleetClaimActionResult raw) {
  return FleetClaimOutcome(
    hardwareKey: raw.hardwareKey,
    outcome: raw.outcome,
    claimState: FleetClaimState.parse(raw.claimState),
    keySlot: raw.keySlot,
    keyGeneration: raw.keyGeneration?.toInt(),
    needsRebootAfterWrite: raw.needsRebootAfterWrite,
    message: raw.message,
    device: raw.summary == null ? null : _mapVaultDevice(raw.summary!),
  );
}

FleetTelemetryState _mapTelemetrySnapshot(
  frb_fleet.DeviceTelemetrySnapshot raw, {
  required DateTime now,
  required Duration staleThreshold,
}) {
  final latestTs = raw.latestTimestampMs?.toInt();
  final eval = evaluateTelemetryFreshness(
    latestTimestampMs: latestTs,
    now: now,
    staleThreshold: staleThreshold,
  );
  return FleetTelemetryState(
    hardwareKey: raw.hardwareKey,
    latestTimestampMs: latestTs,
    latestBatteryMv: raw.latestBatteryMv,
    latestBatteryPercent: raw.latestBatteryPercent,
    latestTemperatureC: raw.latestTemperatureC,
    latestRssi: raw.latestRssi,
    samples: raw.samples
        .map(
          (s) => FleetTelemetryPoint(
            timestampMs: s.timestampMs.toInt(),
            batteryMv: s.batteryMv,
            batteryPercent: s.batteryPercent,
            temperatureC: s.temperatureC,
            rssi: s.rssi,
            routeKind: s.routeKind,
          ),
        )
        .toList(growable: false),
    freshness: eval.freshness,
    age: eval.age,
  );
}
