// ignore_for_file: prefer_initializing_formals
import 'dart:async';

import 'package:flutter/foundation.dart';
import 'package:flutter/services.dart';
import 'package:flutter_rust_bridge/flutter_rust_bridge_for_generated.dart';

import '../bridge/studio_bridge.dart';
import '../rust/api.dart' as frb;
import '../rust/ble.dart' as frb_ble;
import '../rust/lan.dart' as frb_lan;
import 'universal_ble_adapter.dart';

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

/// Abstract LAN transport adapter so tests can inject deterministic barriers
/// and fakes without opening real TCP sockets.
abstract class LanTransportAdapter {
  Future<frb_ble.BleProbedTagConfig> probeTag({
    required BigInt jobId,
    required String host,
    required int port,
    required String deviceKey,
  });

  Future<frb_ble.BleSessionReport> runUploadSession({
    required frb_lan.LanUploadRequest req,
  });
}

/// Default production LAN adapter backed by Rust `od-bridge`.
class RustLanTransportAdapter implements LanTransportAdapter {
  const RustLanTransportAdapter();

  @override
  Future<frb_ble.BleProbedTagConfig> probeTag({
    required BigInt jobId,
    required String host,
    required int port,
    required String deviceKey,
  }) => frb.lanProbeTag(
    jobId: jobId,
    host: host,
    port: port,
    deviceKey: deviceKey,
  );

  @override
  Future<frb_ble.BleSessionReport> runUploadSession({
    required frb_lan.LanUploadRequest req,
  }) => frb.lanRunUploadSession(req: req);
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
    this.lanEndpoint,
    this.conflictReason,
  });

  final String requestedKey;
  final String canonicalTargetId;
  final TargetResolutionStatus resolutionStatus;
  final int membershipGeneration;
  final int profileRevision;
  final int bindingRevision;
  final String? bleAddress;
  final LanEndpoint? lanEndpoint;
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
  final frb_ble.BleProbedTagConfig config;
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
  final String routeKind;
  final bool isProbe;
  final String? bleAddress;
  final LanEndpoint? lanEndpoint;

  TransportAttemptState state = TransportAttemptState.requested;
  bool cancelled = false;
  bool hasWritten = false;
  bool connectAttempted = false;
  bool subscribed = false;
  bool connectionObserved = false;
  bool isConnected = false;
  bool connectTerminal = true;
  bool connectSucceeded = false;
  bool closeObserved = false;
  int connectSeq = 0;

  /// True while either an observed connection is still open, or a successful
  /// `connect()` has not yet been closed by a correlated disconnect event (`B1`).
  bool get needsClose => isConnected || (connectSucceeded && !closeObserved);
  Future<void>? connectFuture;
  Completer<void>? disconnectConfirmed;
  /// Wakes `_completeBleTeardown` on every physical connection state transition
  /// (`true` or `false`) so a late `true` triggers a corrective disconnect (`B1`).
  Completer<void>? teardownWake;

  BigInt? jobId;
  BigInt connectionGeneration = BigInt.zero;
  bool leaseAcquired = false;
  bool leaseReleased = false;
  bool jobIdReleased = false;

  frb.BleLink? link;
  BleDiscoveredCharInfo? charInfo;
  StreamSubscription<bool>? connSub;
  StreamSubscription<Uint8List>? notifySub;
  StreamSubscription<frb_ble.BleTxCommand>? txSub;
  StreamSubscription<frb_ble.BleProgressEvent>? progressSub;
  Future<void> writeChain = Future<void>.value();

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
    required frb_ble.BleProbedTagConfig? Function(String deviceKey)
    cachedConfigFor,
    required Future<void> Function() stopScanBeforeBle,
    required void Function(TransportProbeMetadataDelta delta) onProbeMetadata,
    required VoidCallback onStateChanged,
    LanTransportAdapter lanAdapter = const RustLanTransportAdapter(),
    TransportOwnerFencingChannel? ownerFencingChannel,
    Duration? disconnectTimeoutOverride,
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
       _disconnectTimeoutOverride = disconnectTimeoutOverride;

  final BlePlatformDriver _driver;
  final DeviceRegistry _registry;
  final bool _simulated;
  final ExternalLibrary? _externalLibrary;
  final LanEndpoint? Function(String deviceKey) _pendingLanEndpointFor;
  final frb_ble.BleProbedTagConfig? Function(String deviceKey) _cachedConfigFor;
  final Future<void> Function() _stopScanBeforeBle;
  final void Function(TransportProbeMetadataDelta delta) _onProbeMetadata;
  final VoidCallback _onStateChanged;
  final LanTransportAdapter _lanAdapter;
  final TransportOwnerFencingChannel _ownerFencingChannel;
  final Duration? _disconnectTimeoutOverride;

  bool _bound = false;
  bool _closing = false;
  bool _ownerUnregistered = false;
  int _leaseReleaseCalls = 0;
  Future<void>? _bindFuture;
  Future<void>? _closeFuture;
  BigInt _ownerId = BigInt.zero;
  int _nextAttemptSeq = 1;
  frb_ble.BleTimeoutBudget? _timeoutBudget;

  final Map<String, TransportAttempt> _activeByCanonical = {};
  final Map<String, TransportAttempt> _activeByKey = {};
  final Set<String> _uploadingDeviceKeys = {};
  final Map<String, frb_ble.BleProgressEvent> _progressByDevice = {};
  final Map<String, frb_ble.BleSessionReport> _reportByDevice = {};
  final Set<String> _uncertainDeviceKeys = {};
  final Map<String, Future<void>> _recoveringTargets = {};

  String? _activeUploadDeviceKey;
  BigInt? _activeJobId;
  frb_ble.BleSessionReport? _lastReport;
  frb_ble.BleProgressEvent? _latestProgress;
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
  frb_ble.BleProgressEvent? progressForDevice(String deviceKey) =>
      _progressByDevice[deviceKey];
  frb_ble.BleSessionReport? reportForDevice(String deviceKey) =>
      _reportByDevice[deviceKey];
  frb_ble.BleSessionReport? get lastReport => _lastReport;
  frb_ble.BleProgressEvent? get latestProgress => _latestProgress;
  String? get lastError => _lastError;
  String get lastUploadTrigger => _lastUploadTrigger;
  String get lastUploadTransport => _lastUploadTransport;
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

  /// Resolves [keyOrTargetId] via OD-148 [DeviceRegistry] into a canonical target
  /// binding with verified routes and revisions.
  TransportTargetBinding resolveBinding(String keyOrTargetId) {
    final resolution = _registry.resolveTarget(keyOrTargetId);
    final canonical = resolution.targetId ?? keyOrTargetId;

    String? bleAddress;
    LanEndpoint? lanEndpoint = _pendingLanEndpointFor(keyOrTargetId);

    for (final route in resolution.routes) {
      if (route.kind == RegistryRouteKind.ble && bleAddress == null) {
        bleAddress = route.address;
      } else if ((route.kind == RegistryRouteKind.lan ||
              route.kind == RegistryRouteKind.manualLan) &&
          lanEndpoint == null) {
        lanEndpoint = route.lanEndpoint;
      }
    }

    // Fallback for provisional/transient BLE keys not yet carrying verified routes.
    if (bleAddress == null && !keyOrTargetId.startsWith('lan:')) {
      bleAddress = keyOrTargetId;
    }

    return TransportTargetBinding(
      requestedKey: keyOrTargetId,
      canonicalTargetId: canonical,
      resolutionStatus: resolution.status,
      membershipGeneration: resolution.membershipGeneration,
      profileRevision: resolution.profileRevision,
      bindingRevision: resolution.bindingRevision,
      bleAddress: bleAddress,
      lanEndpoint: lanEndpoint,
      conflictReason: resolution.conflictReason,
    );
  }

  frb_ble.BleSessionReport syntheticReport({
    required BigInt jobId,
    required String deviceKey,
    required String outcome,
    int panelWidth = 0,
    int panelHeight = 0,
    int colorSchemeWire = 0xFF,
    String? error,
  }) {
    return frb_ble.BleSessionReport(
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
  /// error message if a forced route is unavailable.
  ({String? routeKind, String? error}) _selectRoute(
    TransportTargetBinding binding,
    TransportRoutePreference preference,
  ) {
    switch (preference) {
      case TransportRoutePreference.ble:
        if (binding.bleAddress == null || binding.bleAddress!.isEmpty) {
          return (
            routeKind: null,
            error:
                'forced BLE route unavailable for ${binding.canonicalTargetId}',
          );
        }
        return (routeKind: 'ble', error: null);
      case TransportRoutePreference.lan:
        if (binding.lanEndpoint == null) {
          return (
            routeKind: null,
            error:
                'forced LAN route unavailable for ${binding.canonicalTargetId}',
          );
        }
        return (routeKind: 'lan', error: null);
      case TransportRoutePreference.auto:
        if (binding.lanEndpoint != null) {
          return (routeKind: 'lan', error: null);
        }
        if (binding.bleAddress != null && binding.bleAddress!.isNotEmpty) {
          return (routeKind: 'ble', error: null);
        }
        return (
          routeKind: null,
          error: 'no reachable route for ${binding.canonicalTargetId}',
        );
    }
  }

  /// Executes a single probe attempt under the unified target lease and
  /// retirement lifecycle.
  Future<frb_ble.BleProbedTagConfig?> probeTag({
    required String deviceKey,
    required bool force,
    required bool isIgnored,
    required bool isSelected,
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

      final cfg = routeKind == 'lan'
          ? await _runLanProbe(attempt, jobId)
          : await _runWithBleLink(
              attempt,
              jobId,
              binding,
              (link) => link.probe(jobId: jobId),
            );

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
          isSelected &&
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
  Future<frb_ble.BleSessionReport?> sendAfterRendezvous({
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
  Future<frb_ble.BleSessionReport?> sendUpload({
    required String deviceKey,
    String refreshMode = 'full',
    String algorithm = 'burkes',
    int colorSchemeWire = 0xFF,
    int? driveMode,
    Uint8List? encodedImage,
    int rotationDeg = 0,
    String fitMode = 'cover',
    double contrast = 1.0,
    bool autoContrast = false,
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

      final frb_ble.BleSessionReport report;
      if (routeKind == 'lan') {
        report = await _runLanUpload(
          attempt,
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
            autoContrast: autoContrast,
            algorithm: algorithm,
            refreshMode: refreshMode,
          ),
        );
      } else {
        final bleReq = frb_ble.BleUploadSessionRequest(
          jobId: jobId,
          deviceKey: deviceKey,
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
          autoContrast: autoContrast,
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
        report = await _runWithBleLink(
          attempt,
          jobId,
          binding,
          (link) => link.runUpload(req: bleReq),
        );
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
              config: frb_ble.BleProbedTagConfig(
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
        'BLE upload ${report.outcome} ($deviceKey): '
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

  Future<frb_ble.BleProbedTagConfig> _runLanProbe(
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

  Future<frb_ble.BleSessionReport> _runLanUpload(
    TransportAttempt attempt,
    frb_lan.LanUploadRequest req,
  ) async {
    attempt.state = TransportAttemptState.transferring;
    return _lanAdapter.runUploadSession(req: req);
  }

  Future<T> _runWithBleLink<T>(
    TransportAttempt attempt,
    BigInt jobId,
    TransportTargetBinding binding,
    Future<T> Function(frb.BleLink link) run,
  ) async {
    final bleAddress = attempt.bleAddress!;
    final expectedGen = attempt.connectionGeneration;
    var established = false;
    var earlyDisconnected = false;

    void checkAliveOrDisconnected() {
      _checkAttemptAlive(attempt);
      if (earlyDisconnected) {
        throw StateError('platform_disconnected');
      }
    }

    attempt.state = TransportAttemptState.connecting;
    attempt.connSub = _driver.connectionStream(bleAddress).listen((connected) {
      if (attempt.connectionGeneration != expectedGen) {
        return;
      }
      if (connected) {
        attempt.connectionObserved = true;
        attempt.isConnected = true;
        attempt.closeObserved = false;
        attempt.connectSeq += 1;
        final waiter = attempt.disconnectConfirmed;
        if (waiter == null || waiter.isCompleted) {
          attempt.disconnectConfirmed = Completer<void>();
        }
      } else {
        attempt.isConnected = false;
        if (attempt.connectionObserved || attempt.connectSucceeded) {
          attempt.closeObserved = true;
        }
        final waiter = attempt.disconnectConfirmed;
        if (waiter != null && !waiter.isCompleted) {
          waiter.complete();
        }
      }
      final wake = attempt.teardownWake;
      if (wake != null && !wake.isCompleted) {
        wake.complete();
      }
      if (_closing || attempt.isRetiringOrRetired) {
        return;
      }
      if (connected) {
        established = true;
      } else if (established) {
        final link = attempt.link;
        if (link != null && !link.isDisposed) {
          link.onDisconnected(reason: 'platform_disconnected');
        } else {
          earlyDisconnected = true;
        }
      }
    });

    attempt.connectAttempted = true;
    attempt.connectTerminal = false;
    final connectFuture = _driver.connect(bleAddress);
    attempt.connectFuture = connectFuture;
    connectFuture.then(
      (_) {
        attempt.connectTerminal = true;
        attempt.connectSucceeded = true;
      },
      onError: (_) {
        attempt.connectTerminal = true;
      },
    );
    await connectFuture.timeout(_gattConnectTimeout);
    established = true;
    checkAliveOrDisconnected();

    final charInfo = await _driver
        .discoverOpenDisplayChar(bleAddress)
        .timeout(_gattDiscoverTimeout);
    attempt.charInfo = charInfo;
    checkAliveOrDisconnected();

    int? attMtu;
    try {
      attMtu = await _driver
          .requestMtu(bleAddress, 512)
          .timeout(_gattMtuTimeout);
    } catch (_) {
      attMtu = null;
    }
    checkAliveOrDisconnected();

    final activeLink = frb.BleLink.create(
      deviceKey: attempt.requestedKey,
      write: charInfo.write,
      writeWithoutResponse: charInfo.writeWithoutResponse,
      notify: charInfo.notify,
      attMtu: attMtu,
    );
    activeLink.bindOwnerJob(ownerId: _ownerId, jobId: jobId);
    attempt.link = activeLink;

    // Strictly register notification listener BEFORE enabling notifications.
    attempt.notifySub = _driver
        .notificationStream(bleAddress, charInfo.characteristicUuid)
        .listen((data) {
          if (_closing ||
              attempt.isRetiringOrRetired ||
              attempt.connectionGeneration != expectedGen ||
              activeLink.isDisposed) {
            return;
          }
          activeLink.onNotification(data: data);
        });

    await _driver
        .subscribeNotifications(
          bleAddress,
          charInfo.serviceUuid,
          charInfo.characteristicUuid,
        )
        .timeout(_gattSubscribeTimeout);
    attempt.subscribed = true;
    checkAliveOrDisconnected();

    // Race-to-sleep (`OD-154`): request high-performance CI for transfer, then
    // relax to low-power CI as soon as Rust signals `refreshing` (`end_ack`).
    unawaited(
      _driver
          .requestConnectionPriority(
            bleAddress,
            BleConnectionPriorityHint.highPerformance,
          )
          .catchError((_) {}),
    );
    var ciRelaxedForRefresh = false;

    attempt.txSub = activeLink.openTxStream().listen((tx) {
      attempt.writeChain = attempt.writeChain.then((_) async {
        if (_closing ||
            attempt.cancelled ||
            attempt.isRetiringOrRetired ||
            attempt.connectionGeneration != expectedGen ||
            activeLink.isDisposed ||
            frb.isJobCancelled(jobId: jobId)) {
          return;
        }
        attempt.hasWritten = true;
        try {
          await _driver
              .write(
                bleAddress,
                charInfo.serviceUuid,
                charInfo.characteristicUuid,
                Uint8List.fromList(tx.data),
                withResponse: tx.withResponse,
              )
              .timeout(_gattWriteTimeout);
          if (!activeLink.isDisposed &&
              !attempt.isRetiringOrRetired &&
              attempt.connectionGeneration == expectedGen) {
            activeLink.onWriteComplete(writeToken: tx.writeToken);
          }
        } catch (err) {
          if (!activeLink.isDisposed &&
              !attempt.isRetiringOrRetired &&
              attempt.connectionGeneration == expectedGen) {
            activeLink.onWriteComplete(
              writeToken: tx.writeToken,
              error: err.toString(),
            );
          }
        }
      });
    });

    attempt.progressSub = activeLink.openProgressStream().listen((ev) {
      if (_closing ||
          attempt.isRetiringOrRetired ||
          attempt.connectionGeneration != expectedGen ||
          ev.jobId != jobId) {
        return;
      }
      _progressByDevice[attempt.requestedKey] = ev;
      _latestProgress = ev;
      if (ev.stage == 'refreshing' && !ciRelaxedForRefresh) {
        ciRelaxedForRefresh = true;
        unawaited(
          _driver
              .requestConnectionPriority(
                bleAddress,
                BleConnectionPriorityHint.lowPower,
              )
              .catchError((_) {}),
        );
      }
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
    });

    attempt.state = TransportAttemptState.transferring;
    return await run(activeLink);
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
    final link = attempt.link;
    if (link != null && !link.isDisposed) {
      try {
        link.onDisconnected(reason: reason);
      } catch (_) {}
    }

    final future = _executeRetirement(attempt);
    attempt._retirementFuture = future;
    return future;
  }

  Future<void> _executeRetirement(TransportAttempt attempt) async {
    // 3) Dispose link & cancel all subscriptions independently so one throwing
    // step never prevents the others from running.
    try {
      final link = attempt.link;
      if (link != null && !link.isDisposed) {
        link.dispose();
      }
    } catch (_) {}
    attempt.link = null;

    try {
      unawaited(attempt.txSub?.cancel().catchError((_) {}));
    } catch (_) {}
    attempt.txSub = null;

    try {
      unawaited(attempt.progressSub?.cancel().catchError((_) {}));
    } catch (_) {}
    attempt.progressSub = null;

    try {
      await attempt.notifySub?.cancel();
    } catch (_) {}
    attempt.notifySub = null;

    try {
      await attempt.writeChain.timeout(_cmdQueueDrainTimeout, onTimeout: () {});
    } catch (_) {}

    final bleAddress = attempt.bleAddress;

    // 4) Disconnect ONLY if this attempt actually initiated a connection.
    // Keep connSub alive through disconnect and retain the underlying connect
    // future so a late connect winning during teardown cannot release a live
    // lease (`B1`).
    // Skip redundant GATT CCCD unsubscribe() before disconnect (`OD-154`) so
    // the tag's radio drops straight to sleep without an extra GATT round-trip.
    var deferredRelease = false;
    if (attempt.connectAttempted && bleAddress != null) {
      var lastDisconnectSeq = attempt.connectSeq;
      // Use Future.sync so synchronous driver exceptions enter the same recovery
      // path as async Future errors instead of stranding the native lease (B5).
      var activeDisconnect = Future<void>.sync(
        () => _driver.disconnect(bleAddress),
      );
      var disconnectSettled = false;
      try {
        await activeDisconnect.timeout(_gattDisconnectTimeout);
        disconnectSettled = true;
      } on TimeoutException {
        disconnectSettled = false;
        debugPrint(
          'BLE disconnect timed out ($bleAddress, reason=${attempt.retirementReason}); '
          'holding lease until disconnect is confirmed',
        );
      } catch (_) {
        disconnectSettled = true;
      }

      // Allow any disconnect event emitted by the just-settled disconnect()
      // call on an async broadcast stream to be delivered before checking
      // whether a late connect still requires a follow-up disconnect (`B1`).
      if (disconnectSettled) {
        await Future<void>.delayed(Duration.zero);
      }

      // If a late connect won while the initial disconnect was in flight,
      // issue one bounded follow-up disconnect inline before deciding whether
      // deferred recovery is still required (`B1`).
      if (disconnectSettled &&
          attempt.connectTerminal &&
          attempt.isConnected &&
          attempt.connectSeq > lastDisconnectSeq) {
        lastDisconnectSeq = attempt.connectSeq;
        activeDisconnect = Future<void>.sync(
          () => _driver.disconnect(bleAddress),
        );
        try {
          await activeDisconnect.timeout(_gattDisconnectTimeout);
          disconnectSettled = true;
          await Future<void>.delayed(Duration.zero);
        } on TimeoutException {
          disconnectSettled = false;
        } catch (_) {
          disconnectSettled = true;
        }
      }

      final pendingConnect = attempt.connectFuture;
      final needsDeferred =
          !attempt.connectTerminal || !disconnectSettled || attempt.needsClose;
      if (needsDeferred) {
        deferredRelease = true;
        if (disconnectSettled && attempt.needsClose) {
          debugPrint(
            'BLE disconnect returned while still connected ($bleAddress, '
            'reason=${attempt.retirementReason}); holding lease until disconnect event',
          );
        }
        final recoveryToken = _completeBleTeardown(
          attempt: attempt,
          bleAddress: bleAddress,
          pendingConnect: pendingConnect,
          initialDisconnect: disconnectSettled ? null : activeDisconnect,
          initialDisconnectSeq: lastDisconnectSeq,
        );
        _recoveringTargets[attempt.canonicalTargetId] = recoveryToken;
        unawaited(
          recoveryToken.whenComplete(() async {
            try {
              await attempt.connSub?.cancel();
            } catch (_) {}
            attempt.connSub = null;
            if (identical(
              _recoveringTargets[attempt.canonicalTargetId],
              recoveryToken,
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

    if (!deferredRelease) {
      try {
        await attempt.connSub?.cancel();
      } catch (_) {}
      attempt.connSub = null;
      _finalizeLeaseAndJobRelease(attempt);
    }
  }

  Future<void> _completeBleTeardown({
    required TransportAttempt attempt,
    required String bleAddress,
    required Future<void>? pendingConnect,
    required Future<void>? initialDisconnect,
    required int initialDisconnectSeq,
  }) async {
    var lastDisconnectSeq = initialDisconnectSeq;
    if (pendingConnect != null && !attempt.connectTerminal) {
      try {
        await pendingConnect;
      } catch (_) {}
      attempt.connectTerminal = true;
      await Future<void>.delayed(Duration.zero);
    }
    if (initialDisconnect != null) {
      // Only wait for the hung initial disconnect if no transition has already
      // superseded it while the caller was awaiting the disconnect timeout (`B1`).
      if (attempt.needsClose && attempt.connectSeq <= lastDisconnectSeq) {
        try {
          final wake = Completer<void>();
          attempt.teardownWake = wake;
          await Future.any<void>([initialDisconnect, wake.future]);
        } catch (_) {}
      }
    }
    // Loop until connect is terminal AND no observed/successful connection lacks closure (`B1`).
    while (attempt.needsClose) {
      if (attempt.connectSeq > lastDisconnectSeq) {
        lastDisconnectSeq = attempt.connectSeq;
        final wake = Completer<void>();
        attempt.teardownWake = wake;
        final retryDisconnect = Future<void>.sync(
          () => _driver.disconnect(bleAddress),
        );
        try {
          await retryDisconnect.timeout(_gattDisconnectTimeout);
        } catch (_) {}
        if (!attempt.needsClose || attempt.connectSeq > lastDisconnectSeq) {
          continue;
        }
        await wake.future;
        continue;
      }
      final wake = Completer<void>();
      attempt.teardownWake = wake;
      await wake.future;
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
