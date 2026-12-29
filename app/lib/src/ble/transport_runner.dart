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
import '../widgets/error_formatter.dart';
import 'universal_ble_adapter.dart';

export 'ble_attempt_link.dart';
export 'lan_transport_adapter.dart';

part 'transport_runner_models.dart';
part 'transport_runner_routing.dart';
part 'transport_runner_probe_claim.dart';
part 'transport_runner_upload.dart';
part 'transport_runner_link_io.dart';
part 'transport_runner_lifecycle.dart';

sealed class _RunnerLifecycle {
  const _RunnerLifecycle();
}

final class _RunnerUnbound extends _RunnerLifecycle {
  const _RunnerUnbound();
}

final class _RunnerBound extends _RunnerLifecycle {
  const _RunnerBound();
}

final class _RunnerClosing extends _RunnerLifecycle {
  const _RunnerClosing({
    required this.wasBound,
    required this.ownerUnregistered,
  });
  final bool wasBound;
  final bool ownerUnregistered;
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
  final frb_ble.ProbedDisplayConfig? Function(String deviceKey)
  _cachedConfigFor;
  final Future<void> Function() _stopScanBeforeBle;
  final void Function(TransportProbeMetadataDelta delta) _onProbeMetadata;
  final VoidCallback _onStateChanged;
  final LanTransportAdapter _lanAdapter;
  final TransportOwnerFencingChannel _ownerFencingChannel;
  final Duration? _disconnectTimeoutOverride;
  final DateTime Function() _clock;
  final Map<String, DateTime> _failedLanCooldowns = {};

  _RunnerLifecycle _lifecycle = const _RunnerUnbound();
  bool get _bound => switch (_lifecycle) {
    _RunnerUnbound() => false,
    _RunnerBound() => true,
    _RunnerClosing(:final wasBound) => wasBound,
  };
  bool get _closing => _lifecycle is _RunnerClosing;
  bool get _ownerUnregistered => switch (_lifecycle) {
    _RunnerClosing(:final ownerUnregistered) => ownerUnregistered,
    _ => false,
  };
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

  _ProbeSlot _probeSlot = const _ProbeIdle();
  bool get _probing => _probeSlot is _ProbeActive;
  String? get _probingDeviceKey => switch (_probeSlot) {
    _ProbeIdle() => null,
    _ProbeActive(:final deviceKey) => deviceKey,
  };
  TransportAttempt? get _probingAttempt => switch (_probeSlot) {
    _ProbeIdle() => null,
    _ProbeActive(:final attempt) => attempt,
  };
  Future<void>? get _probeFuture => switch (_probeSlot) {
    _ProbeIdle() => null,
    _ProbeActive(:final future) => future,
  };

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

  bool acknowledgeUncertainUpload(String deviceKey) =>
      _uncertainDeviceKeys.remove(deviceKey);

  void clearLastError() {
    _lastError = null;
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
    final ownerId = _ownerId > BigInt.zero
        ? _ownerId
        : frb.bleAllocateOwnerId();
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
    _lifecycle = const _RunnerBound();
  }

  void markLanEndpointFailed(LanEndpoint endpoint) =>
      _markLanEndpointFailedImpl(endpoint);

  void clearLanCooldown(LanEndpoint endpoint) =>
      _clearLanCooldownImpl(endpoint);

  void clearAllLanCooldowns() => _clearAllLanCooldownsImpl();

  bool isLanEndpointInCooldown(LanEndpoint? endpoint) =>
      _isLanEndpointInCooldownImpl(endpoint);

  /// Resolves [keyOrTargetId] via OD-148 [DeviceRegistry] into a canonical target
  /// binding with verified routes, live reachability, and revisions (`OD-183`).
  TransportTargetBinding resolveBinding(String keyOrTargetId) =>
      _resolveBindingImpl(keyOrTargetId);

  /// Returns the active temporary route preference stored in Rust for
  /// [keyOrTargetId], or [TransportRoutePreference.auto] when unset/expired.
  TransportRoutePreference routePreferenceFor(String keyOrTargetId) =>
      _routePreferenceForImpl(keyOrTargetId);

  /// Toggles a temporary (15 min) soft route preference in Rust for
  /// [keyOrTargetId]. Tapping the already-active route clears back to `Auto`.
  TransportRoutePreference toggleRoutePreference(
    String keyOrTargetId,
    TransportRoutePreference target,
  ) => _toggleRoutePreferenceImpl(keyOrTargetId, target);

  /// Projects live BLE and LAN/Thread/Wi-Fi availability for [keyOrTargetId]
  /// directly from the Rust route policy SSOT (`OD-183`).
  TransportRouteAvailability routeAvailabilityFor(String keyOrTargetId) =>
      _routeAvailabilityForImpl(keyOrTargetId);

  /// Returns `true` when [keyOrTargetId] resolves to BLE and its cached panel
  /// dimensions match [width]x[height], allowing direct RGBA pass-through
  /// without synchronous UI-thread PNG encoding (`OD-197`).
  bool canSendDirectRgba(
    String keyOrTargetId, {
    required int width,
    required int height,
  }) => _canSendDirectRgbaImpl(keyOrTargetId, width: width, height: height);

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
  }) => _claimDeviceSec2Impl(
    deviceKey: deviceKey,
    displayName: displayName,
    firmwareVersion: firmwareVersion,
    routeKind: routeKind,
    sessionTtlMs: sessionTtlMs,
    jobId: jobId,
    nowMs: nowMs,
    routePreference: routePreference,
  );

  /// Executes a single probe attempt under the unified target lease and
  /// retirement lifecycle.
  Future<frb_ble.ProbedDisplayConfig?> probeTag({
    required String deviceKey,
    required bool force,
    required bool isIgnored,
    required bool isSelected,
    bool Function()? isStillSelected,
    TransportRoutePreference routePreference = TransportRoutePreference.auto,
  }) => _probeTagImpl(
    deviceKey: deviceKey,
    force: force,
    isIgnored: isIgnored,
    isSelected: isSelected,
    isStillSelected: isStillSelected,
    routePreference: routePreference,
  );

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
  }) => _sendAfterRendezvousImpl(
    deviceKey: deviceKey,
    waitForPeer: waitForPeer,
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

  /// Executes a single upload attempt with synchronous cancellation tracking,
  /// canonical target admission across BLE and LAN, generation-fenced callbacks,
  /// and unified idempotent retirement.
  Future<frb_ble.TransferSessionReport?> sendUpload({
    required String deviceKey,
    String refreshMode = 'full',
    String algorithm = 'burkes',
    int colorSchemeWire = 0xFF,
    int? driveMode,
    Uint8List? rgba,
    int? rgbaWidth,
    int? rgbaHeight,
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
  }) => _sendUploadImpl(
    deviceKey: deviceKey,
    refreshMode: refreshMode,
    algorithm: algorithm,
    colorSchemeWire: colorSchemeWire,
    driveMode: driveMode,
    rgba: rgba,
    rgbaWidth: rgbaWidth,
    rgbaHeight: rgbaHeight,
    encodedImage: encodedImage,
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
    trigger: trigger,
    routePreference: routePreference,
  );

  /// Unified, idempotent, awaitable retirement path for an attempt (`OD-149`).
  Future<void> retireAttempt(TransportAttempt attempt, String reason) =>
      _retireAttemptImpl(attempt, reason);

  Future<void> cancelInFlightProbe() => _cancelInFlightProbeImpl();

  /// Cancels a specific active attempt (if [deviceKey] is provided) or all
  /// active attempts owned by this runner. Never disconnects a device not
  /// owned by this runner.
  Future<void> cancelUpload({String? deviceKey}) =>
      _cancelUploadImpl(deviceKey: deviceKey);

  /// Retires all active attempts owned by this runner via the unified path.
  Future<void> retireAll(String reason) => _retireAllImpl(reason);

  /// Awaitable, idempotent shutdown: marks closing synchronously (rejecting new
  /// admissions), awaits retirement of all owned attempts (keeping leases held
  /// until disconnect finishes), and unregisters `ownerId` from platform fencing.
  Future<void> close({String reason = 'controller_closed'}) {
    final existing = _closeFuture;
    if (existing != null) return existing;
    _lifecycle = _RunnerClosing(
      wasBound: _bound,
      ownerUnregistered: _ownerUnregistered,
    );
    final future = _executeClose(reason);
    _closeFuture = future;
    return future;
  }

  Future<void> _unregisterOwnerOnce() async {
    if (_ownerUnregistered || !_bound || _ownerId <= BigInt.zero) return;
    _lifecycle = const _RunnerClosing(wasBound: true, ownerUnregistered: true);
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
