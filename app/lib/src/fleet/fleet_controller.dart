import 'package:flutter/foundation.dart';

import '../widgets/error_formatter.dart';
import 'fleet_bridge.dart';
import 'fleet_models.dart';

/// Single authoritative owner for fleet vault summaries, telemetry history,
/// stale-telemetry evaluation, and FW 3.0 SEC2 claim/unclaim/rotate flows.
///
/// Never stores or exposes secret key bytes.
class FleetController extends ChangeNotifier {
  FleetController({
    FleetVaultBridge? bridge,
    DateTime Function()? clock,
    this.staleThreshold = kDefaultTelemetryStaleThreshold,
  }) : _bridge = bridge ?? const RustFleetVaultBridge(),
       _clock = clock ?? DateTime.now;

  final FleetVaultBridge _bridge;
  final DateTime Function() _clock;
  final Duration staleThreshold;

  bool _disposed = false;
  bool _loading = false;
  String? _lastError;
  FleetVaultSnapshot _vault = const FleetVaultSnapshot();
  final Map<String, FleetVaultDevice> _vaultByHardwareKey = {};
  final Map<String, FleetTelemetryState> _telemetryByHardwareKey = {};
  FleetClaimFlowState _claimFlow = const FleetClaimFlowState();
  int _activeClaimGeneration = 0;

  bool get isLoading => _loading;
  String? get lastError => _lastError;
  FleetVaultSnapshot get vault => _vault;
  FleetClaimFlowState get claimFlow => _claimFlow;
  DateTime get now => _clock();

  String canonicalizeTargetId(String raw) => _bridge.canonicalizeTargetId(raw);

  String? validateKeyInput(String raw) => _bridge.validateKeyInput(raw);

  FleetVaultDevice? vaultDeviceFor(String deviceKey) {
    final hw = _bridge.canonicalizeTargetId(deviceKey);
    return _vaultByHardwareKey[hw];
  }

  /// Resolves a device's telemetry state (re-evaluating staleness against the
  /// current clock so stale badges stay accurate over time).
  FleetTelemetryState telemetryFor(String deviceKey) {
    final hw = _bridge.canonicalizeTargetId(deviceKey);
    final existing = _telemetryByHardwareKey[hw];
    if (existing == null) {
      return FleetTelemetryState(hardwareKey: hw);
    }
    final eval = evaluateTelemetryFreshness(
      latestTimestampMs: existing.latestTimestampMs,
      now: _clock(),
      staleThreshold: staleThreshold,
    );
    return FleetTelemetryState(
      hardwareKey: hw,
      latestTimestampMs: existing.latestTimestampMs,
      latestBatteryMv: existing.latestBatteryMv,
      latestBatteryPercent: existing.latestBatteryPercent,
      latestTemperatureC: existing.latestTemperatureC,
      latestRssi: existing.latestRssi,
      samples: existing.samples,
      freshness: eval.freshness,
      age: eval.age,
    );
  }

  /// Refreshes redacted vault summaries and telemetry history snapshots from
  /// the protected Rust bridge.
  Future<void> refresh() async {
    if (_disposed) return;
    _loading = true;
    _lastError = null;
    _safeNotify();
    try {
      final summary = await _bridge.fetchVaultSummary();
      if (_disposed) return;
      _applyVaultSnapshot(summary);
      final snaps = _bridge.listTelemetrySnapshots(
        now: _clock(),
        staleThreshold: staleThreshold,
      );
      for (final snap in snaps) {
        _telemetryByHardwareKey[snap.hardwareKey] = snap;
      }
    } catch (e) {
      _lastError = formatStudioError(e, context: 'fleet.refresh');
    } finally {
      _loading = false;
      _safeNotify();
    }
  }

  /// Records a telemetry observation for [deviceKey] and updates its freshness.
  FleetTelemetryState recordTelemetry({
    required String deviceKey,
    int? timestampMs,
    int? batteryMv,
    int capacityEstimatorWire = 0,
    int? temperatureC,
    int? rssi,
    String routeKind = 'ble',
  }) {
    final now = _clock();
    final ts = timestampMs ?? now.millisecondsSinceEpoch;
    final snap = _bridge.recordTelemetry(
      deviceKey: deviceKey,
      timestampMs: ts,
      batteryMv: batteryMv,
      capacityEstimatorWire: capacityEstimatorWire,
      temperatureC: temperatureC,
      rssi: rssi,
      routeKind: routeKind,
      now: now,
      staleThreshold: staleThreshold,
    );
    _telemetryByHardwareKey[snap.hardwareKey] = snap;
    _safeNotify();
    return snap;
  }

  /// Starts a protected FW 3.0 SEC2 claim via Rust. Handles cancellation and
  /// rejected claims cleanly while keeping the device identifiable by its
  /// canonical hardware key.
  Future<FleetClaimOutcome> claimDeviceSec2({
    required String deviceKey,
    String? displayName,
    String? firmwareVersion,
    String routeKind = 'ble',
    int? sessionTtlMs,
  }) async {
    final hw = _bridge.canonicalizeTargetId(deviceKey);
    final generation = ++_activeClaimGeneration;
    final jobId = _bridge.allocateJobId();
    _claimFlow = FleetClaimFlowState(
      phase: FleetClaimPhase.claiming,
      targetDeviceKey: deviceKey,
      canonicalHardwareKey: hw,
      displayName: displayName,
      activeJobId: jobId,
      message: 'Negotiating FW 3.0 SEC2 claim in protected host vault…',
    );
    _safeNotify();

    try {
      final outcome = await _bridge.claimDeviceSec2(
        deviceKey: deviceKey,
        displayName: displayName,
        firmwareVersion: firmwareVersion,
        routeKind: routeKind,
        sessionTtlMs: sessionTtlMs,
        jobId: jobId,
        nowMs: _clock().millisecondsSinceEpoch,
      );
      if (_disposed) return outcome;
      if (outcome.device != null) {
        _upsertVaultDevice(outcome.device!);
      }
      // If user already cancelled this generation while awaiting, preserve cancelled phase.
      if (generation == _activeClaimGeneration &&
          _claimFlow.phase == FleetClaimPhase.cancelled) {
        return FleetClaimOutcome(
          hardwareKey: hw,
          outcome: 'cancelled',
          claimState: outcome.claimState,
          message:
              'Claim cancelled; device $hw remains identifiable for reconnect.',
          device: outcome.device,
        );
      }
      if (generation == _activeClaimGeneration) {
        final phase = switch (outcome.outcome) {
          'claimed' => FleetClaimPhase.succeeded,
          'cancelled' => FleetClaimPhase.cancelled,
          'rejected' || 'locked' => FleetClaimPhase.rejected,
          _ => FleetClaimPhase.error,
        };
        _claimFlow = FleetClaimFlowState(
          phase: phase,
          targetDeviceKey: deviceKey,
          canonicalHardwareKey: outcome.hardwareKey,
          displayName: outcome.device?.displayName ?? displayName,
          message: outcome.message,
          lastOutcome: outcome,
        );
      }
      _safeNotify();
      return outcome;
    } catch (e) {
      final errOutcome = FleetClaimOutcome(
        hardwareKey: hw,
        outcome: 'error',
        claimState:
            _vaultByHardwareKey[hw]?.claimState ?? FleetClaimState.unclaimed,
        message: formatStudioError(e, context: 'fleet.action'),
        device: _vaultByHardwareKey[hw],
      );
      if (!_disposed && generation == _activeClaimGeneration) {
        _claimFlow = FleetClaimFlowState(
          phase: FleetClaimPhase.error,
          targetDeviceKey: deviceKey,
          canonicalHardwareKey: hw,
          displayName: displayName,
          message: errOutcome.message,
          lastOutcome: errOutcome,
        );
        _safeNotify();
      }
      return errOutcome;
    } finally {
      _bridge.releaseJobId(jobId);
    }
  }

  /// Cancels an in-flight claim attempt cleanly while preserving device
  /// identity in the fleet view.
  void cancelActiveClaim() {
    if (_claimFlow.phase != FleetClaimPhase.claiming) return;
    final jobId = _claimFlow.activeJobId;
    if (jobId != null) {
      _bridge.cancelJob(jobId);
    }
    final hw = _claimFlow.canonicalHardwareKey;
    _claimFlow = FleetClaimFlowState(
      phase: FleetClaimPhase.cancelled,
      targetDeviceKey: _claimFlow.targetDeviceKey,
      canonicalHardwareKey: hw,
      displayName: _claimFlow.displayName,
      message:
          'Claim cancelled; device ${hw ?? ''} remains identifiable for reconnect.',
    );
    _safeNotify();
  }

  /// Resets the claim flow banner back to idle.
  void resetClaimFlow() {
    if (_claimFlow.phase == FleetClaimPhase.idle) return;
    _claimFlow = const FleetClaimFlowState();
    _safeNotify();
  }

  /// Unclaims [deviceKey] via Rust, removing stored key slots while keeping
  /// the device identifiable.
  Future<FleetClaimOutcome> unclaimDevice(String deviceKey) async {
    final outcome = await _bridge.unclaimDevice(
      deviceKey: deviceKey,
      nowMs: _clock().millisecondsSinceEpoch,
    );
    if (!_disposed) {
      if (outcome.device != null) {
        _upsertVaultDevice(outcome.device!);
      }
      _safeNotify();
    }
    return outcome;
  }

  /// Rotates the SEC2 key in [slot] for [deviceKey] inside Rust.
  Future<FleetClaimOutcome> rotateDeviceKey(
    String deviceKey, {
    int slot = 0,
  }) async {
    final outcome = await _bridge.rotateDeviceKey(
      deviceKey: deviceKey,
      slot: slot,
      nowMs: _clock().millisecondsSinceEpoch,
    );
    if (!_disposed) {
      if (outcome.device != null) {
        _upsertVaultDevice(outcome.device!);
      }
      _safeNotify();
    }
    return outcome;
  }

  /// Records a device lockout (e.g., rejected claim / `OD_SEC2_STATE_LOCKED`)
  /// while keeping the device identifiable after reconnect.
  Future<FleetClaimOutcome> markDeviceLocked({
    required String deviceKey,
    String? displayName,
    String? firmwareVersion,
    String routeKind = 'ble',
  }) async {
    final outcome = await _bridge.markDeviceLocked(
      deviceKey: deviceKey,
      displayName: displayName,
      firmwareVersion: firmwareVersion,
      routeKind: routeKind,
      nowMs: _clock().millisecondsSinceEpoch,
    );
    if (!_disposed) {
      if (outcome.device != null) {
        _upsertVaultDevice(outcome.device!);
      }
      _safeNotify();
    }
    return outcome;
  }

  /// Explicitly removes only local vault credentials for [deviceKey] without
  /// contacting or unclaiming the physical device.
  Future<FleetClaimOutcome> forgetLocalKey(String deviceKey) async {
    final outcome = await _bridge.forgetLocalKey(
      deviceKey: deviceKey,
      nowMs: _clock().millisecondsSinceEpoch,
    );
    if (!_disposed) {
      if (outcome.device != null) {
        _upsertVaultDevice(outcome.device!);
      }
      _safeNotify();
    }
    return outcome;
  }

  /// Explicitly exports the 32-char lowercase hex key for [deviceKey] in [slot]
  /// for user-initiated Home Assistant copy-paste. Never cached or logged.
  Future<String> exportDeviceKeyHex(String deviceKey, {int slot = 0}) {
    final hw = _bridge.canonicalizeTargetId(deviceKey);
    return _bridge.exportDeviceKeyHex(hardwareId: hw, slot: slot);
  }

  /// Explicitly imports a device key (hex, base64, or `opendisplay.org/l/?...`
  /// QR URL) into the protected SQLite vault via Rust's single parser.
  Future<FleetVaultDevice> importDeviceKeyHex({
    required String deviceKey,
    int slot = 0,
    required String keyHex,
    String? displayName,
  }) async {
    final validationError = _bridge.validateKeyInput(keyHex);
    if (validationError != null) {
      throw FormatException(validationError);
    }
    final hw = _bridge.canonicalizeTargetId(deviceKey);
    if (hw.isEmpty) {
      throw const FormatException('Hardware ID must not be empty.');
    }
    final device = await _bridge.importDeviceKeyHex(
      hardwareId: hw,
      slot: slot,
      keyHex: keyHex,
      displayName: displayName,
    );
    if (!_disposed) {
      _upsertVaultDevice(device);
      _safeNotify();
    }
    return device;
  }

  void _applyVaultSnapshot(FleetVaultSnapshot snapshot) {
    _vault = snapshot;
    _vaultByHardwareKey
      ..clear()
      ..addEntries(snapshot.devices.map((d) => MapEntry(d.hardwareKey, d)));
  }

  void _upsertVaultDevice(FleetVaultDevice device) {
    _vaultByHardwareKey[device.hardwareKey] = device;
    final all = _vaultByHardwareKey.values.toList(growable: false);
    var claimed = 0;
    var locked = 0;
    var unclaimed = 0;
    for (final d in all) {
      switch (d.claimState) {
        case FleetClaimState.claimed:
          claimed++;
        case FleetClaimState.locked:
          locked++;
        case FleetClaimState.unclaimed:
          unclaimed++;
      }
    }
    _vault = FleetVaultSnapshot(
      vaultInitialized: true,
      claimedCount: claimed,
      lockedCount: locked,
      unclaimedCount: unclaimed,
      devices: all,
    );
  }

  void _safeNotify() {
    if (!_disposed) {
      notifyListeners();
    }
  }

  @override
  void dispose() {
    _disposed = true;
    super.dispose();
  }
}
