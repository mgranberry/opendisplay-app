import 'dart:async';
import 'dart:convert';

import 'package:flutter/foundation.dart';
import 'package:flutter/services.dart';
import 'package:flutter_rust_bridge/flutter_rust_bridge_for_generated.dart';

import '../android/companion_device_bridge.dart';

import 'package:universal_ble/universal_ble.dart' as uble;

import '../rust/api.dart' as frb;
import '../rust/ble.dart' as frb_ble;
import '../rust/frb_generated.dart' show RustLib;
import '../rust/fleet.dart' as frb_fleet;
import 'ble_discovery_scanner.dart';
import 'device_registry.dart';
import 'device_registry_models.dart';
import 'remembered_device_store.dart';
import 'transport_runner.dart';

export 'ble_discovery_scanner.dart';
export 'device_registry.dart';
export 'device_registry_models.dart';
export 'transport_runner.dart';

part 'universal_ble_driver.dart';
part 'universal_ble_registry_ops.dart';
part 'universal_ble_transport_ops.dart';

sealed class _BleControllerLifecycle {
  const _BleControllerLifecycle();
}

final class _BleUnbound extends _BleControllerLifecycle {
  const _BleUnbound();
}

final class _BleBound extends _BleControllerLifecycle {
  const _BleBound();
}

final class _BleDisposed extends _BleControllerLifecycle {
  const _BleDisposed();
}

/// Bridges `universal_ble` (or a test `BlePlatformDriver`) to per-connection
/// Rust `BleLink` handles via [TransportRunner], keeping protocol state,
/// retries, timeouts, and image encoding in Rust with zero process-global
/// session locks or sinks.
class BleBridgeController extends ChangeNotifier {
  BleBridgeController({
    required BlePlatformDriver driver,
    this.simulated = false,
    this.externalLibrary,
    RememberedDeviceStore? store,
    DeviceRegistryStore? registryStore,
    DeviceRegistry? registry,
    bool readOnlyMembership = false,
    DateTime Function()? clock,
    Duration observationTtl = const Duration(minutes: 5),
    int maxTransientObservations = 128,
    LanTransportAdapter lanAdapter = const RustLanTransportAdapter(),
    TransportOwnerFencingChannel? ownerFencingChannel,
    Duration? disconnectTimeoutOverride,
    // ignore: prefer_initializing_formals
  }) : _driver = driver,
       _clock = clock ?? DateTime.now {
    _registry =
        registry ??
        DeviceRegistry(
          store: resolveDeviceRegistryStore(
            registryStore: registryStore,
            legacyStore: store,
            simulated: simulated,
          ),
          clock: _clock,
          observationTtl: observationTtl,
          maxTransientObservations: maxTransientObservations,
          readOnlyMembership: readOnlyMembership,
          onChanged: _onRegistryChanged,
        );
    _runner = TransportRunner(
      driver: _driver,
      registry: _registry,
      simulated: simulated,
      externalLibrary: externalLibrary,
      pendingLanEndpointFor: (deviceKey) =>
          _pendingLanEndpoints[deviceKey]?.endpoint,
      cachedConfigFor: cachedConfigFor,
      stopScanBeforeBle: stopScan,
      onProbeMetadata: (delta) => _recordProbedConfig(
        deviceKey: delta.deviceKey,
        expectedMembershipGeneration: delta.expectedMembershipGeneration,
        expectedProfileRevision: delta.expectedProfileRevision,
        config: delta.config,
      ),
      onStateChanged: _safeNotify,
      lanAdapter: lanAdapter,
      ownerFencingChannel: ownerFencingChannel,
      disconnectTimeoutOverride: disconnectTimeoutOverride,
      clock: _clock,
    );
    _scanner = BleDiscoveryScanner(
      driver: _driver,
      registry: _registry,
      clock: _clock,
      deviceStoreChannel: _deviceStoreChannel,
      ensureBound: bind,
      loadRememberedDevices: loadRememberedDevices,
      isDisposed: () => _disposed,
      isUploading: () => isUploading,
      isEffectivelyIgnored: _isEffectivelyIgnored,
      hasCachedConfig: (key) => cachedConfigFor(key) != null,
      visibleTagKeys: () =>
          visibleTags.map((t) => t.deviceKey).toList(growable: false),
      probeTagByKey: (key) => probeTagByKey(key),
      isUserProbeActive: (currentPrefetchKey) =>
          isProbing &&
          probingDeviceKey != null &&
          probingDeviceKey != currentPrefetchKey,
      onStatusChanged: (next, {error}) {
        _status = next;
        if (error != null || next == BleAdapterStatus.scanning) {
          _lastError = error;
        }
        _safeNotify();
      },
      onObservationsChanged: () {
        if (_selectedTargetId == null) {
          final visible = visibleTags;
          if (visible.isNotEmpty) {
            _selectedTargetId = visible.first.deviceKey;
            _selectedFallbackTag = visible.first;
          }
        }
        _safeNotify();
      },
      onVerifiedAliasDiscovered:
          ({
            required String deviceKey,
            required String hardwareId,
            VerifiedRouteBinding? route,
          }) {
            _recordVerifiedAliasIfRemembered(
              deviceKey: deviceKey,
              hardwareId: hardwareId,
              route: route,
            );
          },
      onLanEndpointDiscovered: _runner.clearLanCooldown,
    );
  }

  static const int maxScansPer30s = BleDiscoveryScanner.maxScansPer30s;

  final BlePlatformDriver _driver;
  final bool simulated;
  final ExternalLibrary? externalLibrary;
  final DateTime Function() _clock;
  late final DeviceRegistry _registry;
  late final TransportRunner _runner;
  late final BleDiscoveryScanner _scanner;

  _BleControllerLifecycle _lifecycle = const _BleUnbound();
  bool get _disposed => _lifecycle is _BleDisposed;
  bool get _bound => _lifecycle is _BleBound;
  BleAdapterStatus _status = BleAdapterStatus.ready;
  String? _selectedTargetId;
  frb_ble.DiscoveredDisplay? _selectedFallbackTag;
  static const MethodChannel _deviceStoreChannel = MethodChannel(
    'org.opendisplay.studio/device_store',
  );
  // Ephemeral probed configs for transient (non-remembered) tags only.
  final Map<String, frb_ble.ProbedDisplayConfig> _transientConfigs = {};
  // Short-lived tokenized optimistic overlay for synchronous void UI callbacks
  // (`claimTag`, `ignoreTag`, `restoreIgnoredTag`, `addLanEndpoint`) while their
  // underlying durable commit is in-flight; cleared only if the op's token still
  // owns that key so rapid A -> B -> A toggles never clear newer overlays early.
  int _nextOverlayToken = 0;
  final Map<String, int> _pendingClaimTokens = {};
  final Map<String, int> _pendingIgnoreTokens = {};
  final Map<String, int> _pendingRestoreTokens = {};
  final Map<String, ({int token, LanEndpoint endpoint})> _pendingLanEndpoints =
      {};
  Future<void> _pendingRegistryOps = Future<void>.value();
  String? _lastError;

  StreamSubscription<BleAdapterStatus>? _availSub;
  bool _companionSubscribed = false;
  int _companionRefreshGen = 0;

  DeviceRegistry get registry => _registry;
  TransportRunner get transportRunner => _runner;
  BigInt get ownerId => _runner.ownerId;
  RegistryStorageMode get storageMode => _registry.storageMode;
  DeviceStoreStatus get registryStatus => _registry.status;
  RegistryError? get registryError => _registry.lastError;
  BleAdapterStatus get status => _status;
  List<frb_ble.DiscoveredDisplay> get tags => _registry.projectedTags;
  List<frb_ble.DiscoveredDisplay> get visibleTags {
    final visible = _registry.projectedTags
        .where((tag) => !_isEffectivelyIgnored(tag.deviceKey))
        .toList();
    visible.sort((a, b) {
      final aClaimed = isClaimed(a.deviceKey) ? 0 : 1;
      final bClaimed = isClaimed(b.deviceKey) ? 0 : 1;
      return aClaimed.compareTo(bClaimed);
    });
    return List.unmodifiable(visible);
  }

  List<frb_ble.DiscoveredDisplay> get ignoredTags => List.unmodifiable(
    _registry.projectedTags.where(
      (tag) => _isEffectivelyIgnored(tag.deviceKey),
    ),
  );

  String _overlayKey(String deviceKey) =>
      _registry.findProjectedTag(deviceKey)?.deviceKey ?? deviceKey;

  bool _isEffectivelyIgnored(String deviceKey) {
    final canonical = _overlayKey(deviceKey);
    if (_pendingRestoreTokens.containsKey(deviceKey) ||
        _pendingRestoreTokens.containsKey(canonical)) {
      return false;
    }
    if (_pendingClaimTokens.containsKey(deviceKey) ||
        _pendingClaimTokens.containsKey(canonical)) {
      return false;
    }
    if (_pendingIgnoreTokens.containsKey(deviceKey) ||
        _pendingIgnoreTokens.containsKey(canonical)) {
      return true;
    }
    return _registry.isIgnored(deviceKey);
  }

  bool isClaimed(String deviceKey) {
    final canonical = _overlayKey(deviceKey);
    if (_pendingIgnoreTokens.containsKey(deviceKey) ||
        _pendingIgnoreTokens.containsKey(canonical)) {
      return false;
    }
    if (_pendingClaimTokens.containsKey(deviceKey) ||
        _pendingClaimTokens.containsKey(canonical)) {
      return true;
    }
    return _registry.isClaimed(deviceKey);
  }

  bool isRemembered(String deviceKey) => _registry.isRemembered(deviceKey);
  bool isHeard(String deviceKey) => _registry.isHeard(deviceKey);
  bool isLanDevice(String deviceKey) =>
      _pendingLanEndpoints.containsKey(deviceKey) ||
      _registry.isLanDevice(deviceKey);
  bool isLanReachable(String deviceKey) =>
      _pendingLanEndpoints.containsKey(deviceKey) ||
      _registry.isLanReachable(deviceKey);
  bool hasReachableLanRoute(String deviceKey) => isLanReachable(deviceKey);
  LanEndpoint? lanEndpointFor(String deviceKey) =>
      _pendingLanEndpoints[deviceKey]?.endpoint ??
      _registry.lanEndpointFor(deviceKey);
  LanEndpoint? reachableLanEndpointFor(String deviceKey) =>
      _pendingLanEndpoints[deviceKey]?.endpoint ??
      _registry.reachableLanEndpointFor(deviceKey);
  TransportRouteAvailability routeAvailabilityFor(String deviceKey) =>
      _runner.routeAvailabilityFor(deviceKey);
  bool canSendDirectRgba(
    String deviceKey, {
    required int width,
    required int height,
  }) => _runner.canSendDirectRgba(deviceKey, width: width, height: height);
  TransportRoutePreference routePreferenceFor(String deviceKey) =>
      _runner.routePreferenceFor(deviceKey);
  void toggleRoutePreference(String deviceKey, String routeKind) {
    final target = switch (routeKind) {
      'ble' => TransportRoutePreference.ble,
      'lan' => TransportRoutePreference.lan,
      _ => TransportRoutePreference.auto,
    };
    _runner.toggleRoutePreference(deviceKey, target);
  }

  String? userLabelFor(String deviceKey) => _registry.userLabelFor(deviceKey);
  TargetResolution resolveTarget(String keyOrTargetId) =>
      _registry.resolveTarget(keyOrTargetId);
  bool hasUncertainUpload(String deviceKey) =>
      _runner.hasUncertainUpload(deviceKey);
  bool isTargetRecovering(String keyOrTargetId) =>
      _runner.isTargetRecovering(keyOrTargetId);
  void acknowledgeUncertainUpload(String deviceKey) {
    if (_runner.acknowledgeUncertainUpload(deviceKey)) {
      _safeNotify();
    }
  }

  String? exportLastReportJson() => _exportLastReportJsonImpl();

  frb_ble.DiscoveredDisplay? get selectedTag {
    final id = _selectedTargetId;
    if (id == null) return null;
    return _registry.findProjectedTag(id) ?? _selectedFallbackTag;
  }

  String? get selectedTargetId => _selectedTargetId;
  bool get isScanning => _status == BleAdapterStatus.scanning;
  bool get isUploading => _runner.isUploading;
  bool isUploadingDevice(String deviceKey) =>
      _runner.isUploadingDevice(deviceKey);
  Set<String> get uploadingDeviceKeys => _runner.uploadingDeviceKeys;
  frb_ble.TransferProgressEvent? progressForDevice(String deviceKey) =>
      _runner.progressForDevice(deviceKey);
  frb_ble.TransferSessionReport? reportForDevice(String deviceKey) =>
      _runner.reportForDevice(deviceKey);
  String? lastUploadTransportForDevice(String deviceKey) =>
      _runner.lastUploadTransportForDevice(deviceKey);
  String? get activeUploadDeviceKey => _runner.activeUploadDeviceKey;
  bool get isProbing => _runner.isProbing;
  String? get probingDeviceKey => _runner.probingDeviceKey;
  frb_ble.ProbedDisplayConfig? get selectedTagConfig {
    final sel = selectedTag;
    return sel == null ? null : cachedConfigFor(sel.deviceKey);
  }

  frb_ble.ProbedDisplayConfig? cachedConfigFor(String deviceKey) =>
      _cachedConfigForImpl(deviceKey);

  /// Single authoritative display-name resolver for any known or discovered
  /// display key (`cachedConfigFor(key)?.friendlyName` -> `localName` ->
  /// `deviceKey`).
  String displayNameForKey(String deviceKey) {
    final cfgName = cachedConfigFor(deviceKey)?.friendlyName?.trim();
    if (cfgName != null && cfgName.isNotEmpty) return cfgName;
    for (final tag in tags) {
      if (tag.deviceKey == deviceKey) {
        final local = tag.localName?.trim();
        if (local != null && local.isNotEmpty) return local;
        break;
      }
    }
    return deviceKey;
  }

  frb_ble.TransferSessionReport? get lastReport => _runner.lastReport;
  frb_ble.TransferProgressEvent? get latestProgress => _runner.latestProgress;
  String? get lastError => _runner.lastError ?? _lastError;

  void _onRegistryChanged() {
    if (_disposed) return;
    if (_selectedTargetId == null) {
      final visible = visibleTags;
      if (visible.isNotEmpty) {
        _selectedTargetId = visible.first.deviceKey;
        _selectedFallbackTag = visible.first;
      }
    } else if (_registry.findProjectedTag(_selectedTargetId!) != null) {
      _selectedFallbackTag = _registry.findProjectedTag(_selectedTargetId!);
    }
    _safeNotify();
  }

  /// Waits for any in-flight synchronous facade registry mutations to settle.
  Future<void> flushRegistryMutations() => _pendingRegistryOps;

  /// Safe to call repeatedly without creating duplicate listeners.
  Future<void> bind() async {
    if (_disposed || _bound) return;
    await _runner.bind();
    if (_disposed || _bound) return;
    _lifecycle = const _BleBound();

    _availSub = _driver.availabilityStream.listen((next) {
      if (_disposed) return;
      if (next == BleAdapterStatus.poweredOff ||
          next == BleAdapterStatus.permissionDenied) {
        unawaited(retireAll('adapter_${next.name}', newStatus: next));
      } else {
        _status = next;
        _scanner.syncStatus(next);
        _safeNotify();
      }
    });

    if (!_companionSubscribed) {
      _companionSubscribed = true;
      CompanionDeviceBridge.revision.addListener(_onCompanionRevision);
      unawaited(_refreshCompanionPresence());
    }
  }

  void _onCompanionRevision() {
    if (_disposed) return;
    unawaited(_refreshCompanionPresence());
  }

  Future<void> _refreshCompanionPresence() async {
    if (_disposed) return;
    final gen = ++_companionRefreshGen;
    try {
      final supported = await CompanionDeviceBridge.isSupported();
      if (_disposed || gen != _companionRefreshGen || !supported) return;
      final present = await CompanionDeviceBridge.getPresentDevices();
      if (_disposed || gen != _companionRefreshGen) return;
      if (_registry.updateCompanionPresentMacs(present)) {
        _safeNotify();
      }
    } catch (_) {
      // Non-Android / unmocked test channels fail closed with empty CDM set.
    }
  }

  Future<BleAdapterStatus> startScan({bool requestPermissions = true}) =>
      _scanner.startScan(requestPermissions: requestPermissions);

  Future<void> stopScan() => _scanner.stopScan();

  void selectTag(frb_ble.DiscoveredDisplay tag, {bool autoProbe = true}) {
    if (_disposed) return;
    _selectedTargetId = tag.deviceKey;
    _selectedFallbackTag = tag;
    _lastError = null;
    _runner.clearLastError();
    _safeNotify();
    if (autoProbe && !isUploading && cachedConfigFor(tag.deviceKey) == null) {
      unawaited(probeSelectedTag());
    }
  }

  /// Selects a remembered or observed target by canonical ID or legacy key.
  /// Works even when the remembered target is offline with zero live addresses.
  bool selectTargetById(String keyOrTargetId, {bool autoProbe = true}) {
    if (_disposed) return false;
    final tag = _registry.findProjectedTag(keyOrTargetId);
    if (tag == null) return false;
    selectTag(tag, autoProbe: autoProbe);
    return true;
  }

  void clearSelectedTag() {
    if (_disposed || _selectedTargetId == null) return;
    _selectedTargetId = null;
    _selectedFallbackTag = null;
    _lastError = null;
    _runner.clearLastError();
    if (isProbing) {
      unawaited(_runner.cancelInFlightProbe());
    }
    _safeNotify();
  }

  /// Loads persisted remembered targets and their probed configs.
  Future<void> loadRememberedDevices() => _loadRememberedDevicesImpl();

  /// Reloads the latest durable registry snapshot (e.g. on app resume).
  Future<void> reloadRememberedDevices() => _reloadRememberedDevicesImpl();

  Future<RegistryMutationResult> claimTagAsync(String deviceKey) =>
      _enqueueRegistryOp(() => _claimTagUnlocked(deviceKey));

  void claimTag(String deviceKey) => _claimTagImpl(deviceKey);

  Future<RegistryMutationResult> ignoreTagAsync(String deviceKey) =>
      _enqueueRegistryOp(() => _ignoreTagUnlocked(deviceKey));

  void ignoreTag(String deviceKey) => _ignoreTagImpl(deviceKey);

  Future<RegistryMutationResult> restoreIgnoredTagAsync(String deviceKey) =>
      _enqueueRegistryOp(() => _restoreIgnoredTagUnlocked(deviceKey));

  void restoreIgnoredTag(String deviceKey) => _restoreIgnoredTagImpl(deviceKey);

  /// Explicitly forgets a remembered target (distinct from hiding/ignoring).
  Future<RegistryMutationResult> forgetTag(String deviceKey) =>
      _forgetTagImpl(deviceKey);

  /// Sets or clears a user-assigned rename label on a remembered target.
  Future<RegistryMutationResult> renameTag(String deviceKey, String? label) =>
      _renameTagImpl(deviceKey, label);

  Future<frb_ble.ProbedDisplayConfig?> probeSelectedTag({
    bool force = false,
    TransportRoutePreference routePreference = TransportRoutePreference.auto,
  }) async {
    final tag = selectedTag;
    if (tag == null) return null;
    return probeTagByKey(
      tag.deviceKey,
      force: force,
      routePreference: routePreference,
    );
  }

  Future<frb_ble.ProbedDisplayConfig?> probeTagByKey(
    String deviceKey, {
    bool force = false,
    TransportRoutePreference routePreference = TransportRoutePreference.auto,
  }) => _probeTagByKeyImpl(
    deviceKey,
    force: force,
    routePreference: routePreference,
  );

  /// Runs a live FW 3.0 SEC2 P-256 ECDH claim (`0x0054`/`0x0055`) over the
  /// tag's active BLE or LAN transport.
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

  Future<void> discoverLanTags({int timeoutMs = 1500}) =>
      _scanner.discoverLanTags(timeoutMs: timeoutMs);

  /// Adds or updates a manual LAN endpoint preference (does not mark it online).
  Future<RegistryMutationResult> addLanEndpointAsync({
    required String host,
    int port = 2446,
    String? name,
  }) => _enqueueRegistryOp(
    () => _addLanEndpointUnlocked(host: host, port: port, name: name),
  );

  /// Adds or updates a manual LAN endpoint and returns `false` if invalid.
  bool addLanEndpoint({required String host, int port = 2446, String? name}) =>
      _addLanEndpointImpl(host: host, port: port, name: name);

  Future<void> discoverAndPrefetchConfigs({
    Duration scanDuration = const Duration(seconds: 15),
    bool requestPermissions = false,
  }) => _scanner.discoverAndPrefetchConfigs(
    scanDuration: scanDuration,
    requestPermissions: requestPermissions,
  );

  /// Waits for a remote peer rendezvous without holding a physical target lease,
  /// then re-validates the OD-148 target binding on contact before uploading.
  Future<frb_ble.TransferSessionReport?> sendAfterRendezvous({
    String? deviceKeyOverride,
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
    deviceKeyOverride: deviceKeyOverride,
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

  /// FFI buffer-lifetime contract:
  /// `encodedImage` (`Uint8List`) is copied synchronously across the FRB
  /// boundary into an owned Rust `Vec<u8>` when `bleRunUploadSession` or
  /// `lanRunUploadSession` is invoked, so caller mutations to the Dart list
  /// after the call starts do not alias native memory.
  Future<frb_ble.TransferSessionReport?> sendTestPattern({
    String? deviceKeyOverride,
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
  }) => sendUploadWithRoute(
    deviceKeyOverride: deviceKeyOverride,
    refreshMode: refreshMode,
    algorithm: algorithm,
    colorSchemeWire: colorSchemeWire,
    driveMode: driveMode,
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
    routePreference: TransportRoutePreference.auto,
  );

  /// Executes an upload with an explicit [routePreference] (`auto`, `ble`, or
  /// `lan`). Forced routes fail with a typed `route_unavailable` report rather
  /// than silently switching transports (`OD-149`).
  Future<frb_ble.TransferSessionReport?> sendUploadWithRoute({
    String? deviceKeyOverride,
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
  }) => _sendUploadWithRouteImpl(
    deviceKeyOverride: deviceKeyOverride,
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

  Future<void> cancelUpload({String? deviceKey}) =>
      _cancelUploadImpl(deviceKey: deviceKey);

  Future<void> retireAll(
    String reason, {
    BleAdapterStatus? newStatus = BleAdapterStatus.ready,
  }) => _retireAllImpl(reason, newStatus: newStatus);

  /// Awaitable, idempotent shutdown that keeps target leases held until
  /// disconnect/cleanup finishes before unregistering this engine's owner ID.
  Future<void> close({String reason = 'controller_closed'}) async {
    if (_companionSubscribed) {
      _companionSubscribed = false;
      CompanionDeviceBridge.revision.removeListener(_onCompanionRevision);
    }
    await stopScan();
    await _availSub?.cancel();
    _availSub = null;
    await _runner.close(reason: reason);
  }

  void _safeNotify() {
    if (!_disposed) {
      notifyListeners();
    }
  }

  @override
  void dispose() {
    _lifecycle = const _BleDisposed();
    if (_companionSubscribed) {
      _companionSubscribed = false;
      CompanionDeviceBridge.revision.removeListener(_onCompanionRevision);
    }
    unawaited(_availSub?.cancel());
    _availSub = null;
    // Start unified retirement WITHOUT prematurely releasing Rust owner leases;
    // leases are released only after disconnect/cleanup finishes (or by Android's
    // engine-independent TransportOwnerFencing hook if the isolate dies first).
    unawaited(close(reason: 'controller_disposed'));
    super.dispose();
  }
}
