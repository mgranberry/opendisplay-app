// ignore_for_file: prefer_initializing_formals
import 'dart:async';

import 'package:flutter/foundation.dart';
import 'package:flutter/services.dart';
import 'package:flutter_rust_bridge/flutter_rust_bridge_for_generated.dart';

import '../bridge/studio_bridge.dart';
import '../rust/api.dart' as frb;
import '../rust/ble.dart' as frb_ble;
import '../rust/fleet.dart' as frb_fleet;
import '../rust/frb_generated.dart' show RustLib;
import '../rust/lan.dart' as frb_lan;
import 'universal_ble_adapter.dart';

export 'ble_attempt_link.dart';
export 'lan_transport_adapter.dart';

/// Explicit route preference for probe/upload admission (`OD-149`).
enum TransportRoutePreference {
  /// Host/controller default policy (LAN when configured, otherwise BLE).
  auto,

  /// Require BLE; fail with typed `route_unavailable` rather than falling back.
  ble,

  /// Require LAN; fail with typed `route_unavailable` rather than falling back.
  lan,
}

/// Lifecycle state of a single transport attempt (`OD-149`).
enum TransportAttemptState {
  requested,
  admitted,
  connecting,
  transferring,
  retiring,
  retired,
}

/// Engine-independent platform owner registration channel (`OD-149`).
///
/// Registers this controller's Rust `ownerId` with Android's
/// `TransportOwnerFencingRegistry` so destroying a headless Flutter engine
/// automatically retires its Rust leases even if Dart `dispose()` never runs.
abstract class TransportOwnerFencingChannel {
  /// Registers `ownerId` with the platform fencing registry and returns `true`
  /// only when the platform explicitly acknowledges ownership.
  Future<bool> registerOwner(BigInt ownerId);
  Future<void> unregisterOwner(BigInt ownerId);
}

/// Explicit no-op adapter for platforms without an engine-independent owner
/// fencing registry (desktop/web). Android always uses
/// [MethodChannelTransportOwnerFencing] and requires acknowledgement (`B2`).
class UnsupportedPlatformTransportOwnerFencing
    implements TransportOwnerFencingChannel {
  const UnsupportedPlatformTransportOwnerFencing();

  @override
  Future<bool> registerOwner(BigInt ownerId) async => true;

  @override
  Future<void> unregisterOwner(BigInt ownerId) async {}
}

TransportOwnerFencingChannel defaultTransportOwnerFencingChannel() {
  if (!kIsWeb && defaultTargetPlatform == TargetPlatform.android) {
    return const MethodChannelTransportOwnerFencing();
  }
  return const UnsupportedPlatformTransportOwnerFencing();
}

class MethodChannelTransportOwnerFencing
    implements TransportOwnerFencingChannel {
  const MethodChannelTransportOwnerFencing([
    this._channel = const MethodChannel('org.opendisplay.studio/device_store'),
  ]);

  final MethodChannel _channel;

  @override
  Future<bool> registerOwner(BigInt ownerId) async {
    if (ownerId <= BigInt.zero) return false;
    final ack = await _channel.invokeMethod<bool>('registerTransportOwner', {
      'ownerId': ownerId.toInt(),
    });
    return ack == true;
  }

  @override
  Future<void> unregisterOwner(BigInt ownerId) async {
    if (ownerId <= BigInt.zero) return;
    try {
      await _channel.invokeMethod<bool>('unregisterTransportOwner', {
        'ownerId': ownerId.toInt(),
      });
    } catch (_) {
      // Engine may already be shutting down.
    }
  }
}

/// Resolved target binding derived from OD-148 [DeviceRegistry.resolveTarget].
class TransportTargetBinding {
  const TransportTargetBinding({
    required this.requestedKey,
    required this.canonicalTargetId,
    required this.resolutionStatus,
    required this.membershipGeneration,
    required this.profileRevision,
    required this.bindingRevision,
    this.bleAddress,
    this.bleReachable = false,
    this.bleRssi,
    this.lanEndpoint,
    this.lanReachable = false,
    this.lanIsManual = false,
    this.conflictReason,
  });

  final String requestedKey;
  final String canonicalTargetId;
  final TargetResolutionStatus resolutionStatus;
  final int membershipGeneration;
  final int profileRevision;
  final int bindingRevision;
  final String? bleAddress;
  final bool bleReachable;
  final int? bleRssi;
  final LanEndpoint? lanEndpoint;
  final bool lanReachable;
  final bool lanIsManual;
  final String? conflictReason;

  bool get isBlockedByIdentity =>
      resolutionStatus == TargetResolutionStatus.ambiguous ||
      resolutionStatus == TargetResolutionStatus.conflicted;
}

/// Typed metadata delta emitted by [TransportRunner] for OD-148 [DeviceRegistry].
class TransportProbeMetadataDelta {
  const TransportProbeMetadataDelta({
    required this.deviceKey,
    required this.expectedMembershipGeneration,
    required this.config,
    this.expectedProfileRevision,
  });

  final String deviceKey;
  final int expectedMembershipGeneration;
  final int? expectedProfileRevision;
  final frb_ble.ProbedDisplayConfig config;
}

/// Captures the full ownership tuple for a single probe or upload attempt.
class TransportAttempt {
  TransportAttempt({
    required this.attemptId,
    required this.requestedKey,
    required this.canonicalTargetId,
    required this.routeKind,
    required this.isProbe,
    this.bleAddress,
    this.lanEndpoint,
  });

  final BigInt attemptId;
  final String requestedKey;
  final String canonicalTargetId;
  String routeKind;
  final bool isProbe;
  final String? bleAddress;
  final LanEndpoint? lanEndpoint;

  TransportAttemptState state = TransportAttemptState.requested;
  bool cancelled = false;

  BigInt? jobId;
  BigInt connectionGeneration = BigInt.zero;
  bool leaseAcquired = false;
  bool leaseReleased = false;
  bool jobIdReleased = false;

  BleAttemptLink? bleLink;

  Future<void>? _retirementFuture;
  String? retirementReason;

  bool get isRetiringOrRetired =>
      state == TransportAttemptState.retiring ||
      state == TransportAttemptState.retired;
}

class _CancelledTransportException implements Exception {
  const _CancelledTransportException();
  @override
  String toString() => 'cancelled';
}

class _BusyTransportException implements Exception {
  const _BusyTransportException({this.recovering = false});
  final bool recovering;
  @override
  String toString() => recovering ? 'target_recovering' : 'device busy';
}

/// Owns active transport execution, per-attempt cancellation, generation fencing,
/// and unified idempotent retirement behind [BleBridgeController] (`OD-149`).
///
/// Holds no remembered-device persistence or mirror scheduling logic.
class TransportRunner {
  TransportRunner({
    required BlePlatformDriver driver,
    required DeviceRegistry registry,
    required bool simulated,
    required ExternalLibrary? externalLibrary,
    required LanEndpoint? Function(String deviceKey) pendingLanEndpointFor,
    required frb_ble.ProbedDisplayConfig? Function(String deviceKey)
    cachedConfigFor,
    required Future<void> Function() stopScanBeforeBle,
    required void Function(TransportProbeMetadataDelta delta) onProbeMetadata,
    required VoidCallback onStateChanged,
    LanTransportAdapter lanAdapter = const RustLanTransportAdapter(),
    TransportOwnerFencingChannel? ownerFencingChannel,
    Duration? disconnectTimeoutOverride,
    DateTime Function()? clock,
  }) : _driver = driver,
       _registry = registry,
       _simulated = simulated,
       _externalLibrary = externalLibrary,
       _pendingLanEndpointFor = pendingLanEndpointFor,
       _cachedConfigFor = cachedConfigFor,
       _stopScanBeforeBle = stopScanBeforeBle,
       _onProbeMetadata = onProbeMetadata,
       _onStateChanged = onStateChanged,
       _lanAdapter = lanAdapter,
       _ownerFencingChannel =
           ownerFencingChannel ?? defaultTransportOwnerFencingChannel(),
       _disconnectTimeoutOverride = disconnectTimeoutOverride,
       _clock = clock ?? DateTime.now;

  /// Short in-memory cooldown applied after a pre-transfer LAN connect failure,
  /// cleared immediately on the next mDNS LAN discovery (`OD-183`).
  static const Duration lanFailureCooldown = Duration(seconds: 60);

  final BlePlatformDriver _driver;
  final DeviceRegistry _registry;
  final bool _simulated;
  final ExternalLibrary? _externalLibrary;
  final LanEndpoint? Function(String deviceKey) _pendingLanEndpointFor;
  final frb_ble.ProbedDisplayConfig? Function(String deviceKey) _cachedConfigFor;
  final Future<void> Function() _stopScanBeforeBle;
  final void Function(TransportProbeMetadataDelta delta) _onProbeMetadata;
  final VoidCallback _onStateChanged;
  final LanTransportAdapter _lanAdapter;
  final TransportOwnerFencingChannel _ownerFencingChannel;
  final Duration? _disconnectTimeoutOverride;
  final DateTime Function() _clock;
  final Map<String, DateTime> _failedLanCooldowns = {};

  bool _bound = false;
  bool _closing = false;
  bool _ownerUnregistered = false;
  int _leaseReleaseCalls = 0;
  Future<void>? _bindFuture;
  Future<void>? _closeFuture;
  BigInt _ownerId = BigInt.zero;
  int _nextAttemptSeq = 1;
  frb_ble.TransportTimeoutBudget? _timeoutBudget;

  final Map<String, TransportAttempt> _activeByCanonical = {};
  final Map<String, TransportAttempt> _activeByKey = {};
  final Set<String> _uploadingDeviceKeys = {};
  final Map<String, frb_ble.TransferProgressEvent> _progressByDevice = {};
  final Map<String, frb_ble.TransferSessionReport> _reportByDevice = {};
  final Map<String, String> _lastTransportByDevice = {};
  final Set<String> _uncertainDeviceKeys = {};
  final Map<String, Future<void>> _recoveringTargets = {};

  String? _activeUploadDeviceKey;
  BigInt? _activeJobId;
  frb_ble.TransferSessionReport? _lastReport;
  frb_ble.TransferProgressEvent? _latestProgress;
  String? _lastError;
  String _lastUploadTrigger = 'foreground';
  String _lastUploadTransport = 'ble';

  bool _probing = false;
  String? _probingDeviceKey;
  TransportAttempt? _probingAttempt;
  Future<void>? _probeFuture;

  bool get isBound => _bound;
  bool get isClosing => _closing;
  BigInt get ownerId => _ownerId;
  int get debugLeaseReleaseCalls => _leaseReleaseCalls;
  bool get isUploading => _uploadingDeviceKeys.isNotEmpty;
  bool isUploadingDevice(String deviceKey) =>
      _uploadingDeviceKeys.contains(deviceKey);
  Set<String> get uploadingDeviceKeys => Set.unmodifiable(_uploadingDeviceKeys);
  String? get activeUploadDeviceKey => _activeUploadDeviceKey;
  frb_ble.TransferProgressEvent? progressForDevice(String deviceKey) =>
      _progressByDevice[deviceKey];
  frb_ble.TransferSessionReport? reportForDevice(String deviceKey) =>
      _reportByDevice[deviceKey];
  frb_ble.TransferSessionReport? get lastReport => _lastReport;
  frb_ble.TransferProgressEvent? get latestProgress => _latestProgress;
  String? get lastError => _lastError;
  String get lastUploadTrigger => _lastUploadTrigger;
  String get lastUploadTransport => _lastUploadTransport;
  String? lastUploadTransportForDevice(String deviceKey) =>
      _lastTransportByDevice[deviceKey];
  bool get isProbing => _probing;
  String? get probingDeviceKey => _probingDeviceKey;

  bool isTargetRecovering(String keyOrTargetId) {
    final canonical = resolveBinding(keyOrTargetId).canonicalTargetId;
    return _recoveringTargets.containsKey(canonical);
  }

  bool hasUncertainUpload(String deviceKey) =>
      _uncertainDeviceKeys.contains(deviceKey);

  bool acknowledgeUncertainUpload(String deviceKey) {
    return _uncertainDeviceKeys.remove(deviceKey);
  }

  Duration _budgetDuration(BigInt? ms, int fallbackMs) =>
      Duration(milliseconds: ms?.toInt() ?? fallbackMs);

  Duration get _gattConnectTimeout =>
      _budgetDuration(_timeoutBudget?.gattConnectMs, 12000);
  Duration get _gattDiscoverTimeout =>
      _budgetDuration(_timeoutBudget?.gattDiscoverMs, 8000);
  Duration get _gattMtuTimeout =>
      _budgetDuration(_timeoutBudget?.gattMtuMs, 3000);
  Duration get _gattSubscribeTimeout =>
      _budgetDuration(_timeoutBudget?.gattSubscribeMs, 3000);
  Duration get _gattWriteTimeout =>
      _budgetDuration(_timeoutBudget?.gattWriteMs, 8000);
  Duration get _gattDisconnectTimeout =>
      _disconnectTimeoutOverride ??
      _budgetDuration(_timeoutBudget?.gattDisconnectMs, 3000);
  Duration get _cmdQueueDrainTimeout =>
      _budgetDuration(_timeoutBudget?.cmdQueueDrainMs, 4000);

  /// Binds Rust bridge state and registers this engine's `ownerId` with the
  /// engine-independent platform fencing registry. Concurrent callers share one
  /// in-flight bind future, and `_bound` is published only after registration
  /// is explicitly acknowledged (`B2`).
  Future<void> bind() {
    if (_closing || _bound) return Future<void>.value();
    final existing = _bindFuture;
    if (existing != null) return existing;
    final future = _executeBind();
    _bindFuture = future;
    return future.whenComplete(() {
      if (!_bound && identical(_bindFuture, future)) {
        _bindFuture = null;
      }
    });
  }

  Future<void> _executeBind() async {
    await ensureRustLibInitialized(externalLibrary: _externalLibrary);
    if (_closing || _bound) return;
    final ownerId = _ownerId > BigInt.zero ? _ownerId : frb.bleAllocateOwnerId();
    _ownerId = ownerId;
    final registered = await _ownerFencingChannel.registerOwner(ownerId);
    if (!registered) {
      throw StateError('transport_owner_registration_rejected');
    }
    if (_closing) {
      await _ownerFencingChannel.unregisterOwner(ownerId);
      return;
    }
    _timeoutBudget = frb.bleTimeoutBudget();
    _bound = true;
  }

  static String _lanCooldownKey(LanEndpoint endpoint) =>
      '${endpoint.host}:${endpoint.port}';

  void markLanEndpointFailed(LanEndpoint endpoint) {
    _failedLanCooldowns[_lanCooldownKey(endpoint)] = _clock().add(
      lanFailureCooldown,
    );
  }

  void clearLanCooldown(LanEndpoint endpoint) {
    _failedLanCooldowns.remove(_lanCooldownKey(endpoint));
  }

  void clearAllLanCooldowns() {
    _failedLanCooldowns.clear();
  }

  bool isLanEndpointInCooldown(LanEndpoint? endpoint) {
    if (endpoint == null) return false;
    final key = _lanCooldownKey(endpoint);
    final until = _failedLanCooldowns[key];
    if (until == null) return false;
    if (!_clock().isBefore(until)) {
      _failedLanCooldowns.remove(key);
      return false;
    }
    return true;
  }

  /// Resolves [keyOrTargetId] via OD-148 [DeviceRegistry] into a canonical target
  /// binding with verified routes, live reachability, and revisions (`OD-183`).
  TransportTargetBinding resolveBinding(String keyOrTargetId) {
    final resolution = _registry.resolveTarget(keyOrTargetId);
    final canonical = resolution.targetId ?? keyOrTargetId;

    String? bleAddress;
    var bleReachable = false;
    int? bleRssi;

    final pendingLan = _pendingLanEndpointFor(keyOrTargetId);
    LanEndpoint? lanEndpoint = pendingLan;
    var lanReachable = pendingLan != null;
    var lanIsManual = false;

    for (final route in resolution.routes) {
      if (route.kind == RegistryRouteKind.ble) {
        if (bleAddress == null || (route.reachable && !bleReachable)) {
          bleAddress = route.address;
          bleReachable = route.reachable;
          bleRssi = route.rssi ?? bleRssi;
        } else if (route.reachable &&
            route.rssi != null &&
            (bleRssi == null || route.rssi! > bleRssi)) {
          bleRssi = route.rssi;
        }
      } else if ((route.kind == RegistryRouteKind.lan ||
              route.kind == RegistryRouteKind.manualLan) &&
          route.lanEndpoint != null) {
        final isManual = route.kind == RegistryRouteKind.manualLan;
        if (lanEndpoint == null ||
            (route.reachable && !lanReachable) ||
            (isManual && !lanReachable && !lanIsManual)) {
          lanEndpoint = route.lanEndpoint;
          lanReachable = route.reachable;
          lanIsManual = isManual;
        } else if (route.reachable &&
            lanReachable &&
            lanEndpoint.isThreadLink &&
            !route.lanEndpoint!.isThreadLink) {
          // Prefer Wi-Fi LAN over Thread LAN when both are live.
          lanEndpoint = route.lanEndpoint;
          lanIsManual = isManual;
        }
      }
    }

    // Fallback BLE address for provisional/transient BLE keys or `lan:<MAC>`
    // dual-route keys carrying a verified hardware MAC (`OD-183`).
    if (bleAddress == null) {
      if (!keyOrTargetId.startsWith('lan:')) {
        bleAddress = keyOrTargetId;
      } else {
        bleAddress = normalizeHardwareMac(
          resolution.hardwareId ?? keyOrTargetId,
        );
      }
    }

    return TransportTargetBinding(
      requestedKey: keyOrTargetId,
      canonicalTargetId: canonical,
      resolutionStatus: resolution.status,
      membershipGeneration: resolution.membershipGeneration,
      profileRevision: resolution.profileRevision,
      bindingRevision: resolution.bindingRevision,
      bleAddress: bleAddress,
      bleReachable: bleReachable,
      bleRssi: bleRssi,
      lanEndpoint: lanEndpoint,
      lanReachable: lanReachable,
      lanIsManual: lanIsManual,
      conflictReason: resolution.conflictReason,
    );
  }

  BigInt _nowMsBigInt() => BigInt.from(_clock().millisecondsSinceEpoch);

  /// Evaluates live BLE and LAN/Thread/Wi-Fi availability and route selection
  /// via the single Rust policy owner (`od_host::route_policy`, `OD-183`).
  frb.TransportRouteDecision _evaluateRustRoute(
    TransportTargetBinding binding,
    TransportRoutePreference preference,
  ) {
    final bleConfigured =
        binding.bleAddress != null && binding.bleAddress!.isNotEmpty;
    final lanEndpoint = binding.lanEndpoint;
    final lanInCooldown = isLanEndpointInCooldown(lanEndpoint);
    if (RustLib.instance.initialized) {
      return frb.evaluateTransportRoute(
        targetId: binding.canonicalTargetId,
        bleConfigured: bleConfigured,
        bleReachable: binding.bleReachable,
        bleRssi: binding.bleRssi,
        lanHost: lanEndpoint?.host,
        lanLinkClass: lanEndpoint?.linkClass?.name,
        lanReachable: binding.lanReachable,
        lanInCooldown: lanInCooldown,
        preference: preference.name,
        nowMs: _nowMsBigInt(),
      );
    }
    // Minimal fallback only when a pure Dart unit/widget test runs without
    // loading the native `od_bridge` dynamic library.
    final bleAvailable = bleConfigured && binding.bleReachable;
    final lanAvailable =
        lanEndpoint != null && binding.lanReachable && !lanInCooldown;
    final autoLive = lanAvailable ? 'lan' : (bleAvailable ? 'ble' : null);
    final selected = switch (preference) {
      TransportRoutePreference.ble => bleConfigured ? 'ble' : null,
      TransportRoutePreference.lan => lanEndpoint != null ? 'lan' : null,
      TransportRoutePreference.auto =>
        autoLive ??
            (lanEndpoint != null && !lanInCooldown
                ? 'lan'
                : (bleConfigured
                      ? 'ble'
                      : (lanEndpoint != null ? 'lan' : null))),
    };
    return frb.TransportRouteDecision(
      bleConfigured: bleConfigured,
      bleAvailable: bleAvailable,
      bleRssi: bleAvailable ? binding.bleRssi : null,
      bleStrongSignal: false,
      lanConfigured: lanEndpoint != null,
      lanAvailable: lanAvailable,
      lanInCooldown: lanInCooldown,
      lanIsThread: lanEndpoint?.linkClass == LanLinkClass.thread,
      temporaryOverride: null,
      preferredAutoRoute: autoLive,
      selectedRoute: selected,
    );
  }

  /// Returns the active temporary route preference stored in Rust for
  /// [keyOrTargetId], or [TransportRoutePreference.auto] when unset/expired.
  TransportRoutePreference routePreferenceFor(String keyOrTargetId) {
    final pinned = routeAvailabilityFor(keyOrTargetId).pinnedRoute;
    return switch (pinned) {
      'ble' => TransportRoutePreference.ble,
      'lan' => TransportRoutePreference.lan,
      _ => TransportRoutePreference.auto,
    };
  }

  /// Toggles a temporary (15 min) soft route preference in Rust for
  /// [keyOrTargetId]. Tapping the already-active route clears back to `Auto`.
  TransportRoutePreference toggleRoutePreference(
    String keyOrTargetId,
    TransportRoutePreference target,
  ) {
    final canonical = resolveBinding(keyOrTargetId).canonicalTargetId;
    final nextStr = RustLib.instance.initialized
        ? frb.toggleTransportRouteOverride(
            targetId: canonical,
            routeKind: target.name,
            nowMs: _nowMsBigInt(),
          )
        : null;
    _onStateChanged();
    return switch (nextStr) {
      'ble' => TransportRoutePreference.ble,
      'lan' => TransportRoutePreference.lan,
      _ => TransportRoutePreference.auto,
    };
  }

  void _notifyRustRouteFallback(
    TransportTargetBinding binding,
    String fallbackRoute,
  ) {
    if (!RustLib.instance.initialized) return;
    frb.notifyTransportRouteFallback(
      targetId: binding.canonicalTargetId,
      fallbackRoute: fallbackRoute,
      nowMs: _nowMsBigInt(),
    );
    _onStateChanged();
  }

  /// Projects live BLE and LAN/Thread/Wi-Fi availability for [keyOrTargetId]
  /// directly from the Rust route policy SSOT (`OD-183`).
  TransportRouteAvailability routeAvailabilityFor(String keyOrTargetId) {
    final binding = resolveBinding(keyOrTargetId);
    final d = _evaluateRustRoute(binding, TransportRoutePreference.auto);
    // Hide stale auto-discovered mDNS/Thread LAN badges on BLE-capable devices
    // that are no longer advertising in DNS-SD. Keep manual LAN endpoints and
    // LAN-only devices visible so offline state remains actionable.
    final showLan =
        binding.lanReachable || binding.lanIsManual || !d.bleConfigured;
    return TransportRouteAvailability(
      bleConfigured: d.bleConfigured,
      bleAvailable: d.bleAvailable,
      bleRssi: d.bleRssi,
      bleStrongSignal: d.bleStrongSignal,
      lanEndpoint: showLan ? binding.lanEndpoint : null,
      lanConfigured: showLan && d.lanConfigured,
      lanAvailable: showLan && d.lanAvailable,
      lanInCooldown: showLan && d.lanInCooldown,
      preferredAutoRoute: d.preferredAutoRoute,
      pinnedRoute: showLan ? d.temporaryOverride : null,
    );
  }

  frb_ble.TransferSessionReport syntheticReport({
    required BigInt jobId,
    required String deviceKey,
    required String outcome,
    int panelWidth = 0,
    int panelHeight = 0,
    int colorSchemeWire = 0xFF,
    String? error,
  }) {
    return frb_ble.TransferSessionReport(
      jobId: jobId,
      connectionId: BigInt.zero,
      deviceKey: deviceKey,
      simulated: _simulated,
      attMtu: null,
      maxWriteValue: 0,
      maxWriteNrValue: 0,
      configReadOk: false,
      panelWidth: panelWidth,
      panelHeight: panelHeight,
      colorSchemeWire: colorSchemeWire,
      compressedUpload: false,
      outcome: outcome,
      writes: BigInt.zero,
      retransmissions: BigInt.zero,
      rawBytes: BigInt.zero,
      encodedBytes: BigInt.zero,
      transferUs: BigInt.zero,
      refreshUs: BigInt.zero,
      e2EUs: BigInt.zero,
      error: error,
    );
  }

  /// Selects the concrete route kind (`'ble'` or `'lan'`) or returns a typed
  /// error message if a forced route is unavailable (`OD-183`).
  ///
  /// Delegates route selection to the single Rust policy owner
  /// (`od_host::route_policy`, `OD-183`).
  ({String? routeKind, String? error}) _selectRoute(
    TransportTargetBinding binding,
    TransportRoutePreference preference,
  ) {
    final decision = _evaluateRustRoute(binding, preference);
    if (decision.selectedRoute != null) {
      return (routeKind: decision.selectedRoute, error: null);
    }
    return switch (preference) {
      TransportRoutePreference.ble => (
        routeKind: null,
        error: 'forced BLE route unavailable for ${binding.canonicalTargetId}',
      ),
      TransportRoutePreference.lan => (
        routeKind: null,
        error: 'forced LAN route unavailable for ${binding.canonicalTargetId}',
      ),
      TransportRoutePreference.auto => (
        routeKind: null,
        error: 'no reachable route for ${binding.canonicalTargetId}',
      ),
    };
  }

  bool _canAutoFallbackFromLan(
    TransportAttempt attempt,
    TransportTargetBinding binding,
    TransportRoutePreference preference, {
    required bool lanTransferStarted,
    String? errorMessage,
  }) {
    if (preference != TransportRoutePreference.auto) return false;
    if (attempt.routeKind != 'lan') return false;
    if (lanTransferStarted) return false;
    if (_closing || attempt.cancelled || attempt.isRetiringOrRetired) {
      return false;
    }
    if (binding.bleAddress == null || binding.bleAddress!.isEmpty) {
      return false;
    }
    if (errorMessage != null) {
      final lower = errorMessage.toLowerCase();
      if (lower.contains('cancelled') ||
          lower.contains('busy') ||
          lower.contains('target_recovering')) {
        return false;
      }
    }
    return true;
  }

  /// Executes a single probe attempt under the unified target lease and
  /// retirement lifecycle.
  /// Executes a live FW 3.0 SEC2 claim (`0x0054`/`0x0055`) over the tag's active
  /// BLE or LAN transport under the canonical target lease.
  Future<frb_fleet.FleetClaimActionResult> claimDeviceSec2({
    required String deviceKey,
    String? displayName,
    String? firmwareVersion,
    required String routeKind,
    int? sessionTtlMs,
    BigInt? jobId,
    required int nowMs,
    TransportRoutePreference routePreference = TransportRoutePreference.auto,
  }) async {
    final binding = resolveBinding(deviceKey);
    final hw = binding.canonicalTargetId;
    if (binding.isBlockedByIdentity) {
      return frb_fleet.FleetClaimActionResult(
        hardwareKey: hw,
        outcome: 'error',
        claimState: 'unclaimed',
        needsRebootAfterWrite: false,
        message:
            binding.conflictReason ??
            'Target $hw is ${binding.resolutionStatus.name}.',
      );
    }
    final routeChoice = _selectRoute(binding, routePreference);
    final selectedRoute = routeChoice.routeKind;
    if (selectedRoute == null) {
      return frb_fleet.FleetClaimActionResult(
        hardwareKey: hw,
        outcome: 'error',
        claimState: 'unclaimed',
        needsRebootAfterWrite: false,
        message:
            routeChoice.error ??
            'Tag $hw is not reachable over BLE or LAN; scan nearby or verify network reachability.',
      );
    }

    if (_probing) {
      await cancelInFlightProbe();
    }
    if (_recoveringTargets.containsKey(hw) || _activeByCanonical.containsKey(hw)) {
      return frb_fleet.FleetClaimActionResult(
        hardwareKey: hw,
        outcome: 'error',
        claimState: 'unclaimed',
        needsRebootAfterWrite: false,
        message: 'Tag $hw is busy with another operation; try again shortly.',
      );
    }

    final attempt = TransportAttempt(
      attemptId: BigInt.from(_nextAttemptSeq++),
      requestedKey: deviceKey,
      canonicalTargetId: hw,
      routeKind: selectedRoute,
      isProbe: false,
      bleAddress: binding.bleAddress,
      lanEndpoint: binding.lanEndpoint,
    );
    _activeByCanonical[hw] = attempt;
    _activeByKey[deviceKey] = attempt;
    _onStateChanged();

    try {
      _checkAttemptAlive(attempt);
      await bind();
      _checkAttemptAlive(attempt);
      if (selectedRoute == 'ble') {
        await _stopScanBeforeBle();
      }
      _checkAttemptAlive(attempt);

      final effectiveJobId = jobId ?? frb.allocateJobId();
      attempt.jobId = effectiveJobId;
      if (attempt.cancelled ||
          _closing ||
          frb.isJobCancelled(jobId: effectiveJobId)) {
        frb.cancelUpload(jobId: effectiveJobId);
        return frb_fleet.FleetClaimActionResult(
          hardwareKey: hw,
          outcome: 'cancelled',
          claimState: 'unclaimed',
          needsRebootAfterWrite: false,
          message:
              'Claim cancelled before key provisioning; device identity preserved.',
        );
      }

      _acquireLeaseOrThrow(attempt, effectiveJobId);

      if (selectedRoute == 'lan' && attempt.lanEndpoint != null) {
        attempt.state = TransportAttemptState.transferring;
        return await _lanAdapter.claimDeviceSec2(
          jobId: effectiveJobId,
          host: attempt.lanEndpoint!.host,
          port: attempt.lanEndpoint!.port,
          deviceKey: deviceKey,
          displayName: displayName,
          firmwareVersion: firmwareVersion,
          routeKind: routeKind,
          sessionTtlMs:
              sessionTtlMs != null ? BigInt.from(sessionTtlMs) : null,
          nowMs: BigInt.from(nowMs),
        );
      }

      if (attempt.bleAddress == null) {
        return frb_fleet.FleetClaimActionResult(
          hardwareKey: hw,
          outcome: 'error',
          claimState: 'unclaimed',
          needsRebootAfterWrite: false,
          message: 'No BLE address available for $hw.',
        );
      }

      return await _runWithBleLink(
        attempt,
        effectiveJobId,
        binding,
        (link) => link.claimSec2(
          displayName: displayName,
          firmwareVersion: firmwareVersion,
          sessionTtlMs:
              sessionTtlMs != null ? BigInt.from(sessionTtlMs) : null,
          jobId: effectiveJobId,
          nowMs: BigInt.from(nowMs),
        ),
      );
    } on _CancelledTransportException {
      return frb_fleet.FleetClaimActionResult(
        hardwareKey: hw,
        outcome: 'cancelled',
        claimState: 'unclaimed',
        needsRebootAfterWrite: false,
        message:
            'Claim cancelled before key provisioning; device identity preserved.',
      );
    } catch (e) {
      return frb_fleet.FleetClaimActionResult(
        hardwareKey: hw,
        outcome: 'error',
        claimState: 'unclaimed',
        needsRebootAfterWrite: false,
        message: 'Live SEC2 claim failed: $e',
      );
    } finally {
      await retireAttempt(attempt, 'claim_complete');
      if (identical(_activeByCanonical[hw], attempt)) {
        _activeByCanonical.remove(hw);
      }
      if (identical(_activeByKey[deviceKey], attempt)) {
        _activeByKey.remove(deviceKey);
      }
      _onStateChanged();
    }
  }

  void clearLastError() {
    _lastError = null;
  }

  Future<frb_ble.ProbedDisplayConfig?> probeTag({
    required String deviceKey,
    required bool force,
    required bool isIgnored,
    required bool isSelected,
    bool Function()? isStillSelected,
    TransportRoutePreference routePreference = TransportRoutePreference.auto,
  }) async {
    if (_closing || _uploadingDeviceKeys.contains(deviceKey) || isIgnored) {
      return null;
    }
    if (!force && _cachedConfigFor(deviceKey) != null) {
      return _cachedConfigFor(deviceKey);
    }

    final binding = resolveBinding(deviceKey);
    if (binding.isBlockedByIdentity) {
      if (isSelected) {
        _lastError =
            binding.conflictReason ??
            'Target ${binding.canonicalTargetId} is ${binding.resolutionStatus.name}';
        _onStateChanged();
      }
      return null;
    }
    final routeChoice = _selectRoute(binding, routePreference);
    if (routeChoice.routeKind == null) {
      if (isSelected) {
        _lastError = routeChoice.error;
        _onStateChanged();
      }
      return null;
    }
    final routeKind = routeChoice.routeKind!;

    if (_probing) {
      if (_probingDeviceKey == deviceKey && _probeFuture != null) {
        await _probeFuture;
        return _cachedConfigFor(deviceKey);
      }
      await cancelInFlightProbe();
      if (_closing || _uploadingDeviceKeys.contains(deviceKey) || isIgnored) {
        return null;
      }
    }

    if (_recoveringTargets.containsKey(binding.canonicalTargetId) ||
        _activeByCanonical.containsKey(binding.canonicalTargetId)) {
      return null;
    }

    final attempt = TransportAttempt(
      attemptId: BigInt.from(_nextAttemptSeq++),
      requestedKey: deviceKey,
      canonicalTargetId: binding.canonicalTargetId,
      routeKind: routeKind,
      isProbe: true,
      bleAddress: binding.bleAddress,
      lanEndpoint: binding.lanEndpoint,
    );

    final completer = Completer<void>();
    _probeFuture = completer.future;
    _probing = true;
    _probingDeviceKey = deviceKey;
    _probingAttempt = attempt;
    _activeByCanonical[binding.canonicalTargetId] = attempt;
    _activeByKey[deviceKey] = attempt;
    if (isSelected) {
      _lastError = null;
    }
    _onStateChanged();

    try {
      _checkAttemptAlive(attempt);
      await bind();
      _checkAttemptAlive(attempt);
      if (routeKind == 'ble') {
        await _stopScanBeforeBle();
      }
      _checkAttemptAlive(attempt);

      final jobId = frb.allocateJobId();
      attempt.jobId = jobId;
      if (attempt.cancelled || _closing) {
        frb.cancelUpload(jobId: jobId);
        throw const _CancelledTransportException();
      }

      _acquireLeaseOrThrow(attempt, jobId);

      final frb_ble.ProbedDisplayConfig cfg;
      if (routeKind == 'lan') {
        frb_ble.ProbedDisplayConfig? lanCfg;
        Object? lanErr;
        try {
          lanCfg = await _runLanProbe(attempt, jobId);
        } catch (err) {
          lanErr = err;
        }
        if (lanCfg != null) {
          cfg = lanCfg;
        } else if (_canAutoFallbackFromLan(
          attempt,
          binding,
          routePreference,
          lanTransferStarted: false,
          errorMessage: lanErr?.toString(),
        )) {
          if (binding.lanEndpoint != null) {
            markLanEndpointFailed(binding.lanEndpoint!);
          }
          _notifyRustRouteFallback(binding, 'ble');
          _checkAttemptAlive(attempt);
          attempt.routeKind = 'ble';
          await _stopScanBeforeBle();
          _checkAttemptAlive(attempt);
          cfg = await _runWithBleLink(
            attempt,
            jobId,
            binding,
            (link) => link.probe(jobId: jobId),
          );
        } else {
          throw lanErr ?? StateError('LAN probe failed');
        }
      } else {
        cfg = await _runWithBleLink(
          attempt,
          jobId,
          binding,
          (link) => link.probe(jobId: jobId),
        );
      }

      if (_closing || attempt.cancelled) return null;
      if (cfg.panelWidth > 0 && cfg.panelHeight > 0) {
        _onProbeMetadata(
          TransportProbeMetadataDelta(
            deviceKey: deviceKey,
            expectedMembershipGeneration: binding.membershipGeneration,
            expectedProfileRevision: binding.profileRevision > 0
                ? binding.profileRevision
                : null,
            config: cfg,
          ),
        );
      }
      return cfg;
    } on _BusyTransportException {
      return null;
    } on _CancelledTransportException {
      return null;
    } catch (err) {
      if (!_closing &&
          (isStillSelected?.call() ?? isSelected) &&
          err.toString() != 'probe cancelled' &&
          !attempt.cancelled) {
        _lastError = err.toString();
      }
      return null;
    } finally {
      await retireAttempt(attempt, attempt.retirementReason ?? 'probe_finished');
      if (identical(_probingAttempt, attempt)) {
        _probing = false;
        _probingDeviceKey = null;
        _probingAttempt = null;
        _probeFuture = null;
      }
      if (!completer.isCompleted) {
        completer.complete();
      }
      _onStateChanged();
    }
  }

  /// Waits for an external/remote peer rendezvous WITHOUT acquiring any physical
  /// target lease during the wait, then re-validates the OD-148 target binding
  /// on contact before admitting the upload (`OD-149` acceptance trace #8).
  Future<frb_ble.TransferSessionReport?> sendAfterRendezvous({
    required String deviceKey,
    required Future<bool> Function() waitForPeer,
    String refreshMode = 'full',
    String algorithm = 'burkes',
    int colorSchemeWire = 0xFF,
    int? driveMode,
    Uint8List? encodedImage,
    int rotationDeg = 0,
    String fitMode = 'cover',
    double contrast = 1.0,
    bool autoContrast = false,
    String trigger = 'remote_rendezvous',
    TransportRoutePreference routePreference = TransportRoutePreference.auto,
  }) async {
    if (_closing) return null;
    final before = resolveBinding(deviceKey);
    if (before.isBlockedByIdentity) {
      return syntheticReport(
        jobId: BigInt.zero,
        deviceKey: deviceKey,
        outcome: 'error',
        error: before.conflictReason ?? before.resolutionStatus.name,
      );
    }

    final connected = await waitForPeer();
    if (_closing) return null;
    if (!connected) {
      return syntheticReport(
        jobId: BigInt.zero,
        deviceKey: deviceKey,
        outcome: 'cancelled',
        error: 'rendezvous_cancelled',
      );
    }

    // Re-validate binding after rendezvous before admitting physical I/O.
    final after = resolveBinding(deviceKey);
    if (after.isBlockedByIdentity ||
        after.resolutionStatus == TargetResolutionStatus.missing) {
      return syntheticReport(
        jobId: BigInt.zero,
        deviceKey: deviceKey,
        outcome: 'error',
        error: 'binding_invalid_after_rendezvous',
      );
    }
    if (before.membershipGeneration != after.membershipGeneration ||
        before.bindingRevision != after.bindingRevision ||
        before.profileRevision != after.profileRevision) {
      return syntheticReport(
        jobId: BigInt.zero,
        deviceKey: deviceKey,
        outcome: 'binding_changed',
        error: 'target binding or profile changed during rendezvous',
      );
    }

    return sendUpload(
      deviceKey: deviceKey,
      refreshMode: refreshMode,
      algorithm: algorithm,
      colorSchemeWire: colorSchemeWire,
      driveMode: driveMode,
      encodedImage: encodedImage,
      rotationDeg: rotationDeg,
      fitMode: fitMode,
      contrast: contrast,
      autoContrast: autoContrast,
      trigger: trigger,
      routePreference: routePreference,
    );
  }

  /// Executes a single upload attempt with synchronous cancellation tracking,
  /// canonical target admission across BLE and LAN, generation-fenced callbacks,
  /// and unified idempotent retirement.
  Future<frb_ble.TransferSessionReport?> sendUpload({
    required String deviceKey,
    String refreshMode = 'full',
    String algorithm = 'burkes',
    int colorSchemeWire = 0xFF,
    int? driveMode,
    Uint8List? encodedImage,
    int rotationDeg = 0,
    String fitMode = 'cover',
    double contrast = 1.0,
    double exposure = 1.0,
    double saturation = 1.0,
    double toneMapKnee = 0.0,
    bool autoContrast = false,
    double? gamma,
    double? shadowBoost,
    double? highlightCompress,
    double? vibrance,
    double? sharpen,
    int? mattePx,
    String trigger = 'foreground',
    TransportRoutePreference routePreference = TransportRoutePreference.auto,
  }) async {
    if (_closing) return null;

    final binding = resolveBinding(deviceKey);
    if (binding.isBlockedByIdentity) {
      final err =
          binding.conflictReason ??
          'Target ${binding.canonicalTargetId} is ${binding.resolutionStatus.name}';
      final report = syntheticReport(
        jobId: BigInt.zero,
        deviceKey: deviceKey,
        outcome: 'error',
        error: err,
      );
      _lastReport = report;
      _reportByDevice[deviceKey] = report;
      _lastError = err;
      _onStateChanged();
      return report;
    }

    final routeChoice = _selectRoute(binding, routePreference);
    if (routeChoice.routeKind == null) {
      final report = syntheticReport(
        jobId: BigInt.zero,
        deviceKey: deviceKey,
        outcome: 'route_unavailable',
        error: routeChoice.error,
      );
      _lastReport = report;
      _reportByDevice[deviceKey] = report;
      _lastError = routeChoice.error;
      _onStateChanged();
      return report;
    }
    final routeKind = routeChoice.routeKind!;

    if (_recoveringTargets.containsKey(binding.canonicalTargetId)) {
      return syntheticReport(
        jobId: BigInt.zero,
        deviceKey: deviceKey,
        outcome: 'busy',
        error: 'target_recovering',
      );
    }

    final existingForCanonical = _activeByCanonical[binding.canonicalTargetId];
    if (existingForCanonical != null && !existingForCanonical.isProbe) {
      return syntheticReport(
        jobId: BigInt.zero,
        deviceKey: deviceKey,
        outcome: 'busy',
      );
    }
    if (_uploadingDeviceKeys.contains(deviceKey)) {
      return syntheticReport(
        jobId: BigInt.zero,
        deviceKey: deviceKey,
        outcome: 'busy',
      );
    }

    // Synchronously install the attempt BEFORE notifying listeners or awaiting
    // bind/stopScan so same-turn cancelUpload(deviceKey:) is never lost.
    final attempt = TransportAttempt(
      attemptId: BigInt.from(_nextAttemptSeq++),
      requestedKey: deviceKey,
      canonicalTargetId: binding.canonicalTargetId,
      routeKind: routeKind,
      isProbe: false,
      bleAddress: binding.bleAddress,
      lanEndpoint: binding.lanEndpoint,
    );
    _activeByCanonical[binding.canonicalTargetId] = attempt;
    _activeByKey[deviceKey] = attempt;
    _uploadingDeviceKeys.add(deviceKey);
    _activeUploadDeviceKey = deviceKey;
    _lastUploadTrigger = trigger;
    _lastUploadTransport = routeKind;
    _lastTransportByDevice[deviceKey] = routeKind;
    _latestProgress = null;
    _lastError = null;
    _onStateChanged();

    try {
      _checkAttemptAlive(attempt);
      if (_probing &&
          (_probingDeviceKey == deviceKey ||
              _probingAttempt?.canonicalTargetId ==
                  binding.canonicalTargetId)) {
        await cancelInFlightProbe();
        // Re-register our upload attempt as the canonical owner after probe retired.
        _activeByCanonical[binding.canonicalTargetId] = attempt;
        _activeByKey[deviceKey] = attempt;
        if (_closing) return null;
        _checkAttemptAlive(attempt);
      }

      await bind();
      _checkAttemptAlive(attempt);
      if (routeKind == 'ble') {
        await _stopScanBeforeBle();
      }
      if (_closing) return null;
      _checkAttemptAlive(attempt);

      final jobId = frb.allocateJobId();
      attempt.jobId = jobId;
      _activeJobId = jobId;
      _progressByDevice.remove(deviceKey);
      if (attempt.cancelled || _closing) {
        frb.cancelUpload(jobId: jobId);
        throw const _CancelledTransportException();
      }

      _acquireLeaseOrThrow(attempt, jobId);

      final cached = _cachedConfigFor(deviceKey);
      final fallbackReport =
          (_lastReport != null &&
              _lastReport!.deviceKey == deviceKey &&
              _lastReport!.panelWidth > 0)
          ? _lastReport
          : null;
      final knownWidth = cached?.panelWidth ?? fallbackReport?.panelWidth ?? 0;
      final knownHeight =
          cached?.panelHeight ?? fallbackReport?.panelHeight ?? 0;
      final knownScheme =
          cached?.colorSchemeWire ?? fallbackReport?.colorSchemeWire ?? 0xFF;
      final effectiveWire = colorSchemeWire != 0xFF
          ? colorSchemeWire
          : knownScheme;

      Future<frb_ble.TransferSessionReport> runBleUploadFallbackOrPrimary() async {
        final bleReq = frb_ble.BleUploadSessionRequest(
          jobId: jobId,
          deviceKey: binding.bleAddress ?? deviceKey,
          simulated: _simulated,
          fixtureName: null,
          width: knownWidth,
          height: knownHeight,
          colorSchemeWire: effectiveWire,
          driveMode: driveMode,
          rgba: Uint8List(0),
          encodedImage: encodedImage ?? Uint8List(0),
          rotationDeg: rotationDeg,
          fitMode: fitMode,
          contrast: contrast,
          exposure: exposure,
          saturation: saturation,
          toneMapKnee: toneMapKnee,
          autoContrast: autoContrast,
          gamma: gamma,
          shadowBoost: shadowBoost,
          highlightCompress: highlightCompress,
          vibrance: vibrance,
          sharpen: sharpen,
          mattePx: mattePx,
          algorithm: algorithm,
          refreshMode: refreshMode,
        );
        // Race-to-sleep (`OD-154`): dither locally *before* opening BLE
        // whenever the tag snapshot is already cached.
        if (!_simulated) {
          try {
            await frb.blePrepareUploadFrame(req: bleReq);
          } catch (_) {
            // Non-fatal: `runUpload` will dither after probe/connect if needed.
          }
          _checkAttemptAlive(attempt);
        }
        return _runWithBleLink(
          attempt,
          jobId,
          binding,
          (link) => link.runUpload(req: bleReq),
        );
      }

      final frb_ble.TransferSessionReport report;
      if (routeKind == 'lan') {
        final allowFallback = _canAutoFallbackFromLan(
          attempt,
          binding,
          routePreference,
          lanTransferStarted: false,
        );
        final lanOutcome = await _runLanUpload(
          attempt,
          binding,
          frb_lan.LanUploadRequest(
            jobId: jobId,
            host: binding.lanEndpoint!.host,
            port: binding.lanEndpoint!.port,
            deviceKey: binding.canonicalTargetId,
            encodedImage: encodedImage ?? Uint8List(0),
            width: knownWidth,
            height: knownHeight,
            colorSchemeWire: effectiveWire,
            driveMode: driveMode,
            rotationDeg: rotationDeg,
            fitMode: fitMode,
            contrast: contrast,
            exposure: exposure,
            saturation: saturation,
            toneMapKnee: toneMapKnee,
            autoContrast: autoContrast,
            gamma: gamma,
            shadowBoost: shadowBoost,
            highlightCompress: highlightCompress,
            vibrance: vibrance,
            sharpen: sharpen,
            mattePx: mattePx,
            algorithm: algorithm,
            refreshMode: refreshMode,
          ),
          suppressPreTransferErrorProgress: allowFallback,
        );
        final lanFailedPreTransfer =
            !lanOutcome.transferStarted &&
            (lanOutcome.error != null ||
                (lanOutcome.report != null &&
                    lanOutcome.report!.outcome == 'error'));
        if (lanFailedPreTransfer &&
            _canAutoFallbackFromLan(
              attempt,
              binding,
              routePreference,
              lanTransferStarted: lanOutcome.transferStarted,
              errorMessage:
                  lanOutcome.error?.toString() ?? lanOutcome.report?.error,
            )) {
          markLanEndpointFailed(binding.lanEndpoint!);
          _notifyRustRouteFallback(binding, 'ble');
          _checkAttemptAlive(attempt);
          attempt.routeKind = 'ble';
          _lastUploadTransport = 'ble';
          _lastTransportByDevice[deviceKey] = 'ble';
          _emitSyntheticProgress(
            attempt,
            binding,
            jobId: jobId,
            stage: 'connecting',
            fraction: 0.08,
            panelWidth: knownWidth,
            panelHeight: knownHeight,
            colorSchemeWire: effectiveWire,
          );
          await _stopScanBeforeBle();
          _checkAttemptAlive(attempt);
          report = await runBleUploadFallbackOrPrimary();
        } else if (lanOutcome.error != null) {
          throw lanOutcome.error!;
        } else {
          report = lanOutcome.report!;
        }
      } else {
        report = await runBleUploadFallbackOrPrimary();
      }

      if (_closing) return null;
      _lastReport = report;
      _reportByDevice[deviceKey] = report;
      if (report.outcome == 'uncertain') {
        _uncertainDeviceKeys.add(deviceKey);
      } else {
        _uncertainDeviceKeys.remove(deviceKey);
      }

      if (report.panelWidth > 0 && report.panelHeight > 0) {
        final rustCached =
            frb.bleGetCachedTagConfig(deviceKey: deviceKey) ??
            (binding.canonicalTargetId != deviceKey
                ? frb.bleGetCachedTagConfig(
                    deviceKey: binding.canonicalTargetId,
                  )
                : null);
        if (rustCached != null && rustCached.panelWidth > 0) {
          _onProbeMetadata(
            TransportProbeMetadataDelta(
              deviceKey: deviceKey,
              expectedMembershipGeneration: binding.membershipGeneration,
              expectedProfileRevision: binding.profileRevision > 0
                  ? binding.profileRevision
                  : null,
              config: rustCached,
            ),
          );
        } else {
          final prev = _cachedConfigFor(deviceKey);
          _onProbeMetadata(
            TransportProbeMetadataDelta(
              deviceKey: deviceKey,
              expectedMembershipGeneration: binding.membershipGeneration,
              expectedProfileRevision: binding.profileRevision > 0
                  ? binding.profileRevision
                  : null,
              config: frb_ble.ProbedDisplayConfig(
                deviceKey: deviceKey,
                configReadOk: report.configReadOk,
                panelWidth: report.panelWidth,
                panelHeight: report.panelHeight,
                colorSchemeWire: (prev != null && prev.panelWidth > 0)
                    ? prev.colorSchemeWire
                    : report.colorSchemeWire,
                hasCalibration: prev?.hasCalibration ?? false,
                driveModes: prev?.driveModes ?? const [],
                friendlyName: prev?.friendlyName,
                modelName: prev?.modelName,
                manufacturerName: prev?.manufacturerName,
                deviceLocation: prev?.deviceLocation,
                activeWidthMm: prev?.activeWidthMm ?? 0,
                activeHeightMm: prev?.activeHeightMm ?? 0,
                screenDiagonalTenthsInch: prev?.screenDiagonalTenthsInch ?? 0,
                displayCount: prev?.displayCount ?? 0,
              ),
            ),
          );
        }
      }
      _lastError = report.error;
      debugPrint(
        '${attempt.routeKind.toUpperCase()} upload ${report.outcome} ($deviceKey): '
        'writes=${report.writes} retx=${report.retransmissions} '
        'transfer=${report.transferUs ~/ BigInt.from(1000)}ms '
        'refresh=${report.refreshUs ~/ BigInt.from(1000)}ms '
        'e2e=${report.e2EUs ~/ BigInt.from(1000)}ms'
        '${report.error != null ? " err=${report.error}" : ""}',
      );
      return report;
    } on _BusyTransportException catch (busy) {
      return syntheticReport(
        jobId: attempt.jobId ?? BigInt.zero,
        deviceKey: deviceKey,
        outcome: 'busy',
        error: busy.recovering ? 'target_recovering' : null,
      );
    } on _CancelledTransportException {
      final report = syntheticReport(
        jobId: attempt.jobId ?? BigInt.zero,
        deviceKey: deviceKey,
        outcome: 'cancelled',
      );
      if (!_closing) {
        _lastReport = report;
        _reportByDevice[deviceKey] = report;
      }
      return report;
    } catch (err) {
      final msg = err.toString();
      debugPrint('BLE sendTestPattern error ($deviceKey): $msg');
      final report = syntheticReport(
        jobId: attempt.jobId ?? BigInt.zero,
        deviceKey: deviceKey,
        outcome: 'error',
        error: msg,
      );
      if (!_closing) {
        _lastReport = report;
        _reportByDevice[deviceKey] = report;
        _lastError = msg;
      }
      return report;
    } finally {
      await retireAttempt(
        attempt,
        attempt.retirementReason ?? 'upload_finished',
      );
      _uploadingDeviceKeys.remove(deviceKey);
      _progressByDevice.remove(deviceKey);
      if (_activeUploadDeviceKey == deviceKey) {
        _activeUploadDeviceKey = _uploadingDeviceKeys.isEmpty
            ? null
            : _uploadingDeviceKeys.first;
      }
      if (_uploadingDeviceKeys.isEmpty) {
        _activeJobId = null;
      } else if (_activeJobId == attempt.jobId) {
        _activeJobId = _activeByKey.values
            .where((a) => !a.isProbe && a.jobId != null)
            .map((a) => a.jobId!)
            .firstOrNull;
      }
      _onStateChanged();
    }
  }

  void _checkAttemptAlive(TransportAttempt attempt) {
    if (_closing ||
        attempt.cancelled ||
        attempt.isRetiringOrRetired ||
        (attempt.jobId != null &&
            _bound &&
            frb.isJobCancelled(jobId: attempt.jobId!))) {
      throw const _CancelledTransportException();
    }
  }

  void _acquireLeaseOrThrow(TransportAttempt attempt, BigInt jobId) {
    if (_recoveringTargets.containsKey(attempt.canonicalTargetId)) {
      throw const _BusyTransportException(recovering: true);
    }
    final grant = frb.transportTryAcquireTargetLease(
      canonicalTargetId: attempt.canonicalTargetId,
      ownerId: _ownerId,
      attemptId: attempt.attemptId,
      jobId: jobId,
      routeKind: attempt.routeKind,
    );
    if (!grant.acquired) {
      throw _BusyTransportException(recovering: grant.holderRetiring);
    }
    attempt.leaseAcquired = true;
    attempt.connectionGeneration = grant.connectionGeneration;
    attempt.state = TransportAttemptState.admitted;
  }

  Future<frb_ble.ProbedDisplayConfig> _runLanProbe(
    TransportAttempt attempt,
    BigInt jobId,
  ) async {
    attempt.state = TransportAttemptState.transferring;
    return _lanAdapter.probeTag(
      jobId: jobId,
      host: attempt.lanEndpoint!.host,
      port: attempt.lanEndpoint!.port,
      deviceKey: attempt.canonicalTargetId,
    );
  }

  void _recordProgress(
    TransportAttempt attempt,
    TransportTargetBinding binding,
    frb_ble.TransferProgressEvent ev,
  ) {
    _progressByDevice[attempt.requestedKey] = ev;
    _latestProgress = ev;
    final shouldSyncConfig =
        ev.stage != 'uploading' ||
        _cachedConfigFor(attempt.requestedKey) == null;
    if (shouldSyncConfig && ev.panelWidth > 0 && ev.panelHeight > 0) {
      final rustCached = frb.bleGetCachedTagConfig(
        deviceKey: attempt.requestedKey,
      );
      if (rustCached != null && rustCached.panelWidth > 0) {
        _onProbeMetadata(
          TransportProbeMetadataDelta(
            deviceKey: attempt.requestedKey,
            expectedMembershipGeneration: binding.membershipGeneration,
            config: rustCached,
          ),
        );
      }
    }
    _onStateChanged();
  }

  void _emitSyntheticProgress(
    TransportAttempt attempt,
    TransportTargetBinding binding, {
    required BigInt jobId,
    required String stage,
    required double fraction,
    int panelWidth = 0,
    int panelHeight = 0,
    int colorSchemeWire = 0xFF,
    BigInt? bytesTotal,
    BigInt? bytesSent,
    BigInt? bytesAcked,
    BigInt? writes,
    BigInt? elapsedMs,
  }) {
    final total = bytesTotal ?? BigInt.zero;
    final sent = bytesSent ?? (stage == 'completed' ? total : BigInt.zero);
    final acked = bytesAcked ?? (stage == 'completed' ? total : BigInt.zero);
    _recordProgress(
      attempt,
      binding,
      frb_ble.TransferProgressEvent(
        jobId: jobId,
        stage: stage,
        fraction: fraction.clamp(0.0, 1.0),
        bytesSent: sent,
        bytesAcked: acked,
        totalBytes: total,
        writes: writes ?? BigInt.zero,
        elapsedMs: elapsedMs ?? BigInt.zero,
        panelWidth: panelWidth,
        panelHeight: panelHeight,
        colorSchemeWire: colorSchemeWire,
      ),
    );
  }

  Future<
    ({
      frb_ble.TransferSessionReport? report,
      Object? error,
      bool transferStarted,
    })
  >
  _runLanUpload(
    TransportAttempt attempt,
    TransportTargetBinding binding,
    frb_lan.LanUploadRequest req, {
    bool suppressPreTransferErrorProgress = false,
  }) async {
    final startedAt = DateTime.now();
    attempt.state = TransportAttemptState.connecting;
    var transferStarted = false;
    _emitSyntheticProgress(
      attempt,
      binding,
      jobId: req.jobId,
      stage: 'connecting',
      fraction: 0.08,
      panelWidth: req.width,
      panelHeight: req.height,
      colorSchemeWire: req.colorSchemeWire,
    );
    final progressSub = _lanAdapter.openProgressStream(req.jobId).listen((ev) {
      if (_closing || attempt.isRetiringOrRetired || ev.jobId != req.jobId) {
        return;
      }
      if (ev.stage == 'uploading' ||
          ev.stage == 'refreshing' ||
          ev.stage == 'completed' ||
          ev.bytesSent > BigInt.zero ||
          ev.writes > BigInt.zero) {
        attempt.state = TransportAttemptState.transferring;
        if (ev.bytesSent > BigInt.zero ||
            ev.writes > BigInt.zero ||
            ev.stage == 'refreshing' ||
            ev.stage == 'completed') {
          transferStarted = true;
        }
      }
      if (suppressPreTransferErrorProgress &&
          !transferStarted &&
          ev.stage == 'error') {
        return;
      }
      _recordProgress(attempt, binding, ev);
    });
    frb_ble.TransferSessionReport? report;
    Object? error;
    try {
      report = await _lanAdapter.runUploadSession(req: req);
      if (report.writes > BigInt.zero ||
          report.outcome == 'completed' ||
          report.outcome == 'uncertain') {
        transferStarted = true;
      }
    } catch (err) {
      final errText = err.toString();
      if (errText.contains('UncertainOutcome')) {
        transferStarted = true;
        report = syntheticReport(
          jobId: req.jobId,
          deviceKey: req.deviceKey,
          panelWidth: req.width,
          panelHeight: req.height,
          colorSchemeWire: req.colorSchemeWire,
          outcome: 'uncertain',
          error: errText,
        );
      } else {
        error = err;
      }
    } finally {
      unawaited(progressSub.cancel().catchError((_) {}));
    }
    if (error != null) {
      return (report: null, error: error, transferStarted: transferStarted);
    }
    final resolvedReport = report!;
    final elapsedMs = BigInt.from(
      DateTime.now().difference(startedAt).inMilliseconds,
    );
    final terminalStage = switch (resolvedReport.outcome) {
      'completed' => 'completed',
      'cancelled' => 'cancelled',
      'uncertain' => 'uncertain',
      _ => 'error',
    };
    if (!(suppressPreTransferErrorProgress &&
        !transferStarted &&
        terminalStage == 'error')) {
      _emitSyntheticProgress(
        attempt,
        binding,
        jobId: req.jobId,
        stage: terminalStage,
        fraction: terminalStage == 'completed' ? 1.0 : 0.25,
        panelWidth: resolvedReport.panelWidth > 0
            ? resolvedReport.panelWidth
            : req.width,
        panelHeight: resolvedReport.panelHeight > 0
            ? resolvedReport.panelHeight
            : req.height,
        colorSchemeWire: resolvedReport.colorSchemeWire != 0xFF
            ? resolvedReport.colorSchemeWire
            : req.colorSchemeWire,
        bytesTotal: resolvedReport.rawBytes,
        bytesSent: resolvedReport.rawBytes,
        bytesAcked: terminalStage == 'completed'
            ? resolvedReport.rawBytes
            : BigInt.zero,
        writes: resolvedReport.writes,
        elapsedMs: elapsedMs,
      );
    }
    return (
      report: resolvedReport,
      error: null,
      transferStarted: transferStarted,
    );
  }

  Future<T> _runWithBleLink<T>(
    TransportAttempt attempt,
    BigInt jobId,
    TransportTargetBinding binding,
    Future<T> Function(frb.BleLink link) run,
  ) {
    final expectedGen = attempt.connectionGeneration;
    attempt.state = TransportAttemptState.connecting;
    final bleLink = BleAttemptLink(
      driver: _driver,
      bleAddress: attempt.bleAddress!,
      requestedKey: attempt.requestedKey,
      ownerId: _ownerId,
      jobId: jobId,
      timeouts: BleAttemptLinkTimeouts(
        connect: _gattConnectTimeout,
        discover: _gattDiscoverTimeout,
        mtu: _gattMtuTimeout,
        subscribe: _gattSubscribeTimeout,
        write: _gattWriteTimeout,
        disconnect: _gattDisconnectTimeout,
        cmdQueueDrain: _cmdQueueDrainTimeout,
      ),
      isAttemptAlive: () =>
          !_closing &&
          !attempt.cancelled &&
          !attempt.isRetiringOrRetired &&
          attempt.connectionGeneration == expectedGen,
      checkAttemptAlive: () => _checkAttemptAlive(attempt),
      onTransferring: () {
        attempt.state = TransportAttemptState.transferring;
      },
      onProgress: (ev) => _recordProgress(attempt, binding, ev),
    );
    attempt.bleLink = bleLink;
    return bleLink.execute(run);
  }

  /// Unified, idempotent, awaitable retirement path for an attempt (`OD-149`).
  ///
  /// Normal completion, targeted cancel, probe cancel, global shutdown, and
  /// exception cleanup all coalesce onto this single future. The Rust target
  /// lease remains HELD until disconnect/cleanup confirms completion.
  Future<void> retireAttempt(TransportAttempt attempt, String reason) {
    final existing = attempt._retirementFuture;
    if (existing != null) {
      return existing;
    }

    attempt.cancelled = true;
    attempt.retirementReason ??= reason;
    attempt.state = TransportAttemptState.retiring;

    // 1) Mark lease retiring in Rust WITHOUT releasing it yet.
    if (attempt.leaseAcquired && !attempt.leaseReleased && _bound) {
      try {
        frb.transportMarkLeaseRetiring(
          canonicalTargetId: attempt.canonicalTargetId,
          ownerId: _ownerId,
          attemptId: attempt.attemptId,
          connectionGeneration: attempt.connectionGeneration,
        );
      } catch (_) {}
    }

    // 2) Signal cancellation to Rust and disconnect live link outside any lock.
    if (attempt.jobId != null && _bound) {
      try {
        frb.cancelUpload(jobId: attempt.jobId!);
      } catch (_) {}
    }
    attempt.bleLink?.signalDisconnected(reason);

    final future = _executeRetirement(attempt);
    attempt._retirementFuture = future;
    return future;
  }

  Future<void> _executeRetirement(TransportAttempt attempt) async {
    // 3) Close the per-attempt BLE link (if any). The link reports physical
    // closure via a sealed outcome and never releases Rust leases itself.
    final bleLink = attempt.bleLink;
    attempt.bleLink = null;
    if (bleLink == null) {
      _finalizeLeaseAndJobRelease(attempt);
      return;
    }

    final closeOutcome = await bleLink.close(
      attempt.retirementReason ?? 'retired',
    );
    switch (closeOutcome) {
      case BleLinkClosed():
        _finalizeLeaseAndJobRelease(attempt);
      case BleLinkRecoveryPending(:final recoveryFuture):
        _recoveringTargets[attempt.canonicalTargetId] = recoveryFuture;
        unawaited(
          recoveryFuture.whenComplete(() {
            if (identical(
              _recoveringTargets[attempt.canonicalTargetId],
              recoveryFuture,
            )) {
              _recoveringTargets.remove(attempt.canonicalTargetId);
            }
            _finalizeLeaseAndJobRelease(attempt);
            if (_closing && _recoveringTargets.isEmpty) {
              unawaited(_unregisterOwnerOnce());
            }
            _onStateChanged();
          }),
        );
    }
  }

  void _finalizeLeaseAndJobRelease(TransportAttempt attempt) {
    if (identical(_activeByCanonical[attempt.canonicalTargetId], attempt)) {
      _activeByCanonical.remove(attempt.canonicalTargetId);
    }
    if (identical(_activeByKey[attempt.requestedKey], attempt)) {
      _activeByKey.remove(attempt.requestedKey);
    }
    if (attempt.leaseAcquired && !attempt.leaseReleased && _bound) {
      attempt.leaseReleased = true;
      try {
        final released = frb.transportReleaseTargetLease(
          canonicalTargetId: attempt.canonicalTargetId,
          ownerId: _ownerId,
          attemptId: attempt.attemptId,
          connectionGeneration: attempt.connectionGeneration,
        );
        if (released) {
          _leaseReleaseCalls += 1;
        }
      } catch (_) {}
    }
    if (attempt.jobId != null && !attempt.jobIdReleased && _bound) {
      attempt.jobIdReleased = true;
      try {
        frb.releaseJobId(jobId: attempt.jobId!);
      } catch (_) {}
    }
    attempt.state = TransportAttemptState.retired;
  }

  Future<void> cancelInFlightProbe() async {
    final attempt = _probingAttempt;
    if (attempt != null) {
      await retireAttempt(attempt, 'probe_superseded');
    }
    final pending = _probeFuture;
    if (pending != null) {
      try {
        await pending;
      } catch (_) {}
    }
  }

  /// Cancels a specific active attempt (if [deviceKey] is provided) or all
  /// active attempts owned by this runner. Never disconnects a device not
  /// owned by this runner.
  Future<void> cancelUpload({String? deviceKey}) async {
    if (deviceKey != null) {
      final canonical = resolveBinding(deviceKey).canonicalTargetId;
      final attempt =
          _activeByKey[deviceKey] ?? _activeByCanonical[canonical];
      if (attempt == null) {
        // This runner owns no active attempt for deviceKey; never issue an
        // unrelated platform disconnect.
        return;
      }
      await retireAttempt(attempt, 'user_cancelled');
      return;
    }

    await retireAll('user_cancelled');
  }

  /// Retires all active attempts owned by this runner via the unified path.
  Future<void> retireAll(String reason) async {
    final uniqueAttempts = <TransportAttempt>{
      ..._activeByCanonical.values,
      ..._activeByKey.values,
      ?_probingAttempt,
    };
    if (uniqueAttempts.isEmpty) return;
    await Future.wait(
      uniqueAttempts.map((a) => retireAttempt(a, reason)),
    );
  }

  /// Awaitable, idempotent shutdown: marks closing synchronously (rejecting new
  /// admissions), awaits retirement of all owned attempts (keeping leases held
  /// until disconnect finishes), and unregisters `ownerId` from platform fencing.
  Future<void> close({String reason = 'controller_closed'}) {
    final existing = _closeFuture;
    if (existing != null) return existing;
    _closing = true;
    final future = _executeClose(reason);
    _closeFuture = future;
    return future;
  }

  Future<void> _unregisterOwnerOnce() async {
    if (_ownerUnregistered || !_bound || _ownerId <= BigInt.zero) return;
    _ownerUnregistered = true;
    await _ownerFencingChannel.unregisterOwner(_ownerId);
  }

  Future<void> _executeClose(String reason) async {
    await retireAll(reason);
    // Keep `_ownerId` registered with native platform fencing while any
    // deferred BLE teardown (`_recoveringTargets`) still holds a live Rust
    // lease (`B1`): if Android destroys the engine before `connectionStream`
    // emits `false`, `retireRegistration` sweeps `_ownerId` instead of
    // orphaning the lease.
    if (_recoveringTargets.isEmpty) {
      await _unregisterOwnerOnce();
    }
  }
}
