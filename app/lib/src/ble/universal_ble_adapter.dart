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

/// Typed adapter states returned to `OD-43` and Studio UI callers.
enum BleAdapterStatus {
  ready,
  poweredOff,
  permissionDenied,
  unsupported,
  scanning,
  error,
}

/// Platform-normalized GATT characteristic metadata passed from `BlePlatformDriver`
/// into Rust `bleOnGattReady`.
class BleDiscoveredCharInfo {
  const BleDiscoveredCharInfo({
    required this.serviceUuid,
    required this.characteristicUuid,
    required this.write,
    required this.writeWithoutResponse,
    required this.notify,
  });

  final String serviceUuid;
  final String characteristicUuid;
  final bool write;
  final bool writeWithoutResponse;
  final bool notify;
}

/// Raw advertisement normalized once from the platform scanner (`universal_ble` or test fake).
class BlePlatformAdv {
  const BlePlatformAdv({
    required this.deviceKey,
    this.localName,
    this.serviceUuids16 = const [],
    this.manufacturerEntries = const [],
    this.rssi,
  });

  final String deviceKey;
  final String? localName;
  final List<int> serviceUuids16;
  final List<frb_ble.BleMsdEntry> manufacturerEntries;
  final int? rssi;
}

/// BLE connection interval / priority hint passed to the OS GATT stack (`OD-154`).
enum BleConnectionPriorityHint { balanced, highPerformance, lowPower }

/// Abstract platform BLE driver so `OD-31` traces can be replayed in tests
/// without a physical radio while production uses `UniversalBlePlatformDriver`.
abstract class BlePlatformDriver {
  Stream<BleAdapterStatus> get availabilityStream;
  Stream<BlePlatformAdv> get scanStream;
  Stream<bool> connectionStream(String deviceKey);
  Stream<Uint8List> notificationStream(String deviceKey, String charUuid);

  Future<BleAdapterStatus> ensureReady({bool requestPermissions = true});
  Future<void> startScan();
  Future<void> stopScan();
  Future<void> connect(String deviceKey);
  Future<void> disconnect(String deviceKey);
  Future<BleDiscoveredCharInfo> discoverOpenDisplayChar(String deviceKey);
  Future<int?> requestMtu(String deviceKey, int mtu);
  Future<void> requestConnectionPriority(
    String deviceKey,
    BleConnectionPriorityHint priority,
  );
  Future<void> subscribeNotifications(
    String deviceKey,
    String serviceUuid,
    String charUuid,
  );
  Future<void> unsubscribe(
    String deviceKey,
    String serviceUuid,
    String charUuid,
  );
  Future<void> write(
    String deviceKey,
    String serviceUuid,
    String charUuid,
    Uint8List data, {
    required bool withResponse,
  });
}

/// Live `universal_ble` implementation of [`BlePlatformDriver`].
///
/// Buffer lifetime & copy contract:
/// - Outbound `write` receives a `Uint8List` from `frb.BleBridgeCommand.data`
///   copied once across the FRB boundary from Rust; it is valid for the duration
///   of the platform GATT write call and not retained afterwards.
/// - Inbound `notificationStream` `Uint8List` chunks are forwarded synchronously
///   into `frb.bleOnNotification` and copied once into Rust's `BleAdapterSession`
///   FIFO receive queue.
class UniversalBlePlatformDriver implements BlePlatformDriver {
  static final String _odServiceUuid = uble.BleUuidParser.string('2446');
  static final String _odCharUuid = uble.BleUuidParser.string('2446');

  @override
  Stream<BleAdapterStatus> get availabilityStream =>
      uble.UniversalBle.availabilityStream.map(_mapAvailability);

  @override
  Stream<BlePlatformAdv> get scanStream => uble.UniversalBle.scanStream.map(
    (d) => BlePlatformAdv(
      deviceKey: d.deviceId,
      localName: d.name ?? d.rawName,
      serviceUuids16: _extract16BitServices(d.services),
      manufacturerEntries: d.manufacturerDataList
          .map((m) => frb_ble.BleMsdEntry(companyId: m.companyId, payload: m.payload))
          .toList(growable: false),
      rssi: d.rssi,
    ),
  );

  @override
  Stream<bool> connectionStream(String deviceKey) =>
      uble.UniversalBle.connectionStream(deviceKey);

  @override
  Stream<Uint8List> notificationStream(String deviceKey, String charUuid) =>
      uble.UniversalBle.characteristicValueStream(deviceKey, charUuid);

  @override
  Future<BleAdapterStatus> ensureReady({bool requestPermissions = true}) async {
    final avail = await uble.UniversalBle.getBluetoothAvailabilityState();
    final mapped = _mapAvailability(avail);
    if (mapped != BleAdapterStatus.ready) {
      return mapped;
    }
    var granted = await uble.UniversalBle.hasPermissions();
    if (!granted && requestPermissions) {
      try {
        await uble.UniversalBle.requestPermissions();
      } catch (_) {
        // Check hasPermissions() below regardless of platform exception shape.
      }
      granted = await uble.UniversalBle.hasPermissions();
    }
    return granted ? BleAdapterStatus.ready : BleAdapterStatus.permissionDenied;
  }

  @override
  Future<void> startScan() => uble.UniversalBle.startScan();

  @override
  Future<void> stopScan() => uble.UniversalBle.stopScan();

  @override
  Future<void> connect(String deviceKey) => uble.UniversalBle.connect(
    deviceKey,
    timeout: const Duration(seconds: 15),
    autoConnect: false,
    platformConfig: uble.ConnectionPlatformConfig(
      android: uble.AndroidConnectionOptions(closeGattOnDetach: true),
    ),
  );

  @override
  Future<void> disconnect(String deviceKey) => uble.UniversalBle.disconnect(
    deviceKey,
    timeout: const Duration(seconds: 5),
  );

  @override
  Future<BleDiscoveredCharInfo> discoverOpenDisplayChar(
    String deviceKey,
  ) async {
    final services = await uble.UniversalBle.discoverServices(deviceKey);
    for (final svc in services) {
      if (svc.uuid.toLowerCase() != _odServiceUuid) continue;
      for (final ch in svc.characteristics) {
        if (ch.uuid.toLowerCase() != _odCharUuid) continue;
        return BleDiscoveredCharInfo(
          serviceUuid: svc.uuid,
          characteristicUuid: ch.uuid,
          write: ch.properties.contains(uble.CharacteristicProperty.write),
          writeWithoutResponse: ch.properties.contains(
            uble.CharacteristicProperty.writeWithoutResponse,
          ),
          notify: ch.properties.contains(uble.CharacteristicProperty.notify),
        );
      }
    }
    throw StateError('OpenDisplay GATT characteristic 0x2446 not found');
  }

  @override
  Future<int?> requestMtu(String deviceKey, int mtu) async {
    try {
      return await uble.UniversalBle.requestMtu(deviceKey, mtu);
    } catch (_) {
      return null;
    }
  }

  @override
  Future<void> requestConnectionPriority(
    String deviceKey,
    BleConnectionPriorityHint priority,
  ) async {
    final mapped = switch (priority) {
      BleConnectionPriorityHint.balanced => uble.BleConnectionPriority.balanced,
      BleConnectionPriorityHint.highPerformance =>
        uble.BleConnectionPriority.highPerformance,
      BleConnectionPriorityHint.lowPower => uble.BleConnectionPriority.lowPower,
    };
    try {
      await uble.UniversalBle.requestConnectionPriority(deviceKey, mapped);
    } catch (_) {
      // Best-effort: unsupported on desktop/web/iOS or already disconnecting.
    }
  }

  @override
  Future<void> subscribeNotifications(
    String deviceKey,
    String serviceUuid,
    String charUuid,
  ) => uble.UniversalBle.subscribeNotifications(deviceKey, serviceUuid, charUuid);

  @override
  Future<void> unsubscribe(
    String deviceKey,
    String serviceUuid,
    String charUuid,
  ) => uble.UniversalBle.unsubscribe(deviceKey, serviceUuid, charUuid);

  @override
  Future<void> write(
    String deviceKey,
    String serviceUuid,
    String charUuid,
    Uint8List data, {
    required bool withResponse,
  }) => uble.UniversalBle.write(
    deviceKey,
    serviceUuid,
    charUuid,
    data,
    withoutResponse: !withResponse,
  );

  static BleAdapterStatus _mapAvailability(uble.AvailabilityState state) {
    return switch (state) {
      uble.AvailabilityState.poweredOn => BleAdapterStatus.ready,
      uble.AvailabilityState.poweredOff => BleAdapterStatus.poweredOff,
      uble.AvailabilityState.unauthorized => BleAdapterStatus.permissionDenied,
      uble.AvailabilityState.unsupported => BleAdapterStatus.unsupported,
      _ => BleAdapterStatus.error,
    };
  }

  static List<int> _extract16BitServices(List<String> uuids) {
    final out = <int>[];
    for (final u in uuids) {
      final lower = u.toLowerCase();
      if (lower == '2446' || lower == _odServiceUuid) {
        out.add(0x2446);
      }
    }
    return out;
  }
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
      onVerifiedAliasDiscovered: ({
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

  /// Links a newly observed transport route (e.g., LAN mDNS `mac` matching a
  /// remembered BLE device) onto the existing canonical [RememberedTarget].
  /// Never writes to storage for unremembered transient devices.
  void _recordVerifiedAliasIfRemembered({
    required String deviceKey,
    required String hardwareId,
    VerifiedRouteBinding? route,
  }) {
    if (_disposed || _registry.readOnlyMembership) return;
    final matchingTarget = _registry.snapshot.targets
        .where(
          (t) =>
              t.matchesKey(deviceKey) ||
              t.hardwareId == hardwareId ||
              normalizeHardwareMac(t.legacyDeviceKey) == hardwareId,
        )
        .toList(growable: false);
    if (matchingTarget.isEmpty) return;
    // Unauthenticated BLE/mDNS discovery packets must never persist a durable
    // `identityConflict` against an already-verified target or conflicting user
    // preferences (which would brick all future sends).
    for (final t in matchingTarget) {
      if (t.hardwareId != null && t.hardwareId != hardwareId) {
        return;
      }
    }
    if (matchingTarget.length > 1) {
      final first = matchingTarget.first;
      final hasPrefConflict = matchingTarget.skip(1).any(
        (other) =>
            first.claimed != other.claimed ||
            first.ignored != other.ignored ||
            (first.userLabel != null &&
                other.userLabel != null &&
                first.userLabel != other.userLabel),
      );
      if (hasPrefConflict) return;
    }
    final primary = matchingTarget.first;
    final alreadyKnown =
        matchingTarget.length == 1 &&
        primary.hardwareId == hardwareId &&
        (primary.targetId == deviceKey ||
            primary.legacyDeviceKey == deviceKey ||
            primary.verifiedAliases.contains(deviceKey)) &&
        (route == null || primary.verifiedRoutes.contains(route));
    if (alreadyKnown) return;
    unawaited(
      _enqueueRegistryOp(() async {
        await _registry.execute(
          RecordVerifiedAliasCommand(
            deviceKey: deviceKey,
            hardwareId: hardwareId,
            route: route,
          ),
        );
      }),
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

  bool _disposed = false;
  bool _bound = false;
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
    _registry.projectedTags.where((tag) => _isEffectivelyIgnored(tag.deviceKey)),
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
  String? exportLastReportJson() {
    final report = _runner.lastReport;
    if (report == null) return null;
    return const JsonEncoder.withIndent('  ').convert({
      'trigger': _runner.lastUploadTrigger,
      'transport': _runner.lastUploadTransport,
      'jobId': report.jobId.toString(),
      'deviceKey': report.deviceKey,
      'outcome': report.outcome,
      'panelWidth': report.panelWidth,
      'panelHeight': report.panelHeight,
      'colorSchemeWire': report.colorSchemeWire,
      'compressedUpload': report.compressedUpload,
      'rawBytes': report.rawBytes.toString(),
      'encodedBytes': report.encodedBytes.toString(),
      'writes': report.writes.toString(),
      'retransmissions': report.retransmissions.toString(),
      'transferUs': report.transferUs.toString(),
      'refreshUs': report.refreshUs.toString(),
      'e2eUs': report.e2EUs.toString(),
      'error': report.error,
    });
  }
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
  frb_ble.ProbedDisplayConfig? cachedConfigFor(String deviceKey) {
    final local =
        _registry.cachedConfigFor(deviceKey) ?? _transientConfigs[deviceKey];
    if (!RustLib.instance.initialized) return local;
    final rust = frb.bleGetCachedTagConfig(deviceKey: deviceKey);
    if (rust == null || rust.panelWidth <= 0) return local;
    if (local == null) return rust;
    // Prefer Rust's freshly-evaluated driveModes (e.g. newly-enabled multi-pass
    // modes) over stale serialized `supported` flags from older Dart cache JSON.
    if (rust.driveModes.isNotEmpty) {
      return frb_ble.ProbedDisplayConfig(
        deviceKey: local.deviceKey,
        configReadOk: local.configReadOk || rust.configReadOk,
        panelWidth: local.panelWidth > 0 ? local.panelWidth : rust.panelWidth,
        panelHeight:
            local.panelHeight > 0 ? local.panelHeight : rust.panelHeight,
        colorSchemeWire: local.colorSchemeWire,
        hasCalibration: local.hasCalibration || rust.hasCalibration,
        driveModes: rust.driveModes,
        friendlyName: local.friendlyName ?? rust.friendlyName,
        modelName: local.modelName ?? rust.modelName,
        manufacturerName: local.manufacturerName ?? rust.manufacturerName,
        deviceLocation: local.deviceLocation ?? rust.deviceLocation,
        activeWidthMm:
            local.activeWidthMm > 0 ? local.activeWidthMm : rust.activeWidthMm,
        activeHeightMm: local.activeHeightMm > 0
            ? local.activeHeightMm
            : rust.activeHeightMm,
        screenDiagonalTenthsInch: local.screenDiagonalTenthsInch > 0
            ? local.screenDiagonalTenthsInch
            : rust.screenDiagonalTenthsInch,
        displayCount:
            local.displayCount > 0 ? local.displayCount : rust.displayCount,
        capacityEstimatorWire:
            local.capacityEstimatorWire ?? rust.capacityEstimatorWire,
        powerModeWire: local.powerModeWire ?? rust.powerModeWire,
      );
    }
    return local;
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
    _bound = true;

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

  void _recordProbedConfig({
    required String deviceKey,
    required int expectedMembershipGeneration,
    required frb_ble.ProbedDisplayConfig config,
    int? expectedProfileRevision,
  }) {
    if (config.panelWidth <= 0 || config.panelHeight <= 0) return;
    if (expectedMembershipGeneration <= 0) {
      // Transient (non-remembered) tag: keep config ephemeral in memory only.
      _transientConfigs[deviceKey] = DeviceRegistry.mergeCachedConfig(
        _transientConfigs[deviceKey],
        config,
      );
      return;
    }
    _enqueueRegistryOp(() async {
      final res = await _registry.execute(
        ApplyProbeMetadataCommand(
          deviceKey: deviceKey,
          expectedMembershipGeneration: expectedMembershipGeneration,
          expectedProfileRevision: expectedProfileRevision,
          config: config,
        ),
      );
      if (!_disposed && res.error != null) {
        _lastError = res.error!.message;
        _safeNotify();
      }
    });
  }

  Future<T> _enqueueRegistryOp<T>(Future<T> Function() op) {
    final completer = Completer<T>();
    _pendingRegistryOps = _pendingRegistryOps.catchError((_) {}).then((_) async {
      try {
        completer.complete(await op());
      } catch (err, st) {
        completer.completeError(err, st);
      }
    });
    return completer.future;
  }

  /// Loads persisted remembered targets and their probed configs.
  /// Single-flight: concurrent callers share the same in-flight future.
  Future<void> loadRememberedDevices() async {
    if (_disposed) return;
    await _pendingRegistryOps.catchError((_) {});
    if (_disposed) return;
    await _registry.load();
    if (_disposed) return;
    if (_selectedTargetId == null) {
      final visible = visibleTags;
      if (visible.isNotEmpty) {
        _selectedTargetId = visible.first.deviceKey;
        _selectedFallbackTag = visible.first;
      }
    }
    if (_registry.lastError != null) {
      _lastError = _registry.lastError!.message;
    }
    _safeNotify();
  }

  /// Reloads the latest durable registry snapshot (e.g. on app resume).
  Future<void> reloadRememberedDevices() async {
    if (_disposed) return;
    await _registry.reload();
    if (_disposed) return;
    if (_selectedTargetId != null &&
        _registry.findProjectedTag(_selectedTargetId!) == null) {
      final visible = visibleTags;
      _selectedTargetId = visible.isNotEmpty ? visible.first.deviceKey : null;
      _selectedFallbackTag = visible.isNotEmpty ? visible.first : null;
    }
    _safeNotify();
  }

  void _runOptimisticRegistryCommand({
    required int Function(int token) applyOverlay,
    required Future<RegistryMutationResult> Function() runUnlocked,
    required void Function(int token) clearOverlay,
  }) {
    final token = ++_nextOverlayToken;
    applyOverlay(token);
    _safeNotify();
    unawaited(
      _enqueueRegistryOp(() async {
        try {
          await runUnlocked();
        } finally {
          clearOverlay(token);
          _safeNotify();
        }
      }),
    );
  }

  void _selectIfUnset(String deviceKey) {
    if (_selectedTargetId != null) return;
    final found = _registry.findProjectedTag(deviceKey);
    if (found != null) {
      _selectedTargetId = found.deviceKey;
      _selectedFallbackTag = found;
    }
  }

  void _deselectAndCancelIfSelected(String deviceKey) {
    final canonical = _overlayKey(deviceKey);
    if (_selectedTargetId != deviceKey && _selectedTargetId != canonical) {
      return;
    }
    final visible = visibleTags;
    _selectedTargetId = visible.isNotEmpty ? visible.first.deviceKey : null;
    _selectedFallbackTag = visible.isNotEmpty ? visible.first : null;
    if (isProbing &&
        (probingDeviceKey == deviceKey || probingDeviceKey == canonical)) {
      unawaited(_runner.cancelInFlightProbe());
    }
  }

  Future<RegistryMutationResult> _claimTagUnlocked(String deviceKey) async {
    if (_disposed) {
      return RegistryMutationResult(
        committed: false,
        revision: _registry.revision,
        rejectedReason: 'disposed',
      );
    }
    final res = await _registry.execute(ClaimTargetCommand(deviceKey: deviceKey));
    if (_disposed) return res;
    if (res.committed) {
      final transientCfg = _transientConfigs.remove(deviceKey);
      if (transientCfg != null && (res.membershipGeneration ?? 0) > 0) {
        await _registry.execute(
          ApplyProbeMetadataCommand(
            deviceKey: deviceKey,
            expectedMembershipGeneration: res.membershipGeneration!,
            config: transientCfg,
          ),
        );
      }
      _selectIfUnset(deviceKey);
      if (!isUploading && !isScanning && cachedConfigFor(deviceKey) == null) {
        unawaited(probeTagByKey(deviceKey));
      }
    } else if (res.error != null) {
      _lastError = res.error!.message;
    }
    _safeNotify();
    return res;
  }

  Future<RegistryMutationResult> claimTagAsync(String deviceKey) =>
      _enqueueRegistryOp(() => _claimTagUnlocked(deviceKey));

  void claimTag(String deviceKey) {
    if (_disposed) return;
    final key = _overlayKey(deviceKey);
    _runOptimisticRegistryCommand(
      applyOverlay: (token) {
        _pendingIgnoreTokens.remove(key);
        _pendingRestoreTokens.remove(key);
        _pendingClaimTokens[key] = token;
        _selectIfUnset(deviceKey);
        return token;
      },
      runUnlocked: () => _claimTagUnlocked(deviceKey),
      clearOverlay: (token) {
        if (_pendingClaimTokens[key] == token) {
          _pendingClaimTokens.remove(key);
        }
      },
    );
  }

  Future<RegistryMutationResult> _ignoreTagUnlocked(String deviceKey) async {
    if (_disposed) {
      return RegistryMutationResult(
        committed: false,
        revision: _registry.revision,
        rejectedReason: 'disposed',
      );
    }
    final res = await _registry.execute(IgnoreTargetCommand(deviceKey: deviceKey));
    if (_disposed) return res;
    if (res.committed) {
      _deselectAndCancelIfSelected(deviceKey);
    } else if (res.error != null) {
      _lastError = res.error!.message;
    }
    _safeNotify();
    return res;
  }

  Future<RegistryMutationResult> ignoreTagAsync(String deviceKey) =>
      _enqueueRegistryOp(() => _ignoreTagUnlocked(deviceKey));

  void ignoreTag(String deviceKey) {
    if (_disposed) return;
    final key = _overlayKey(deviceKey);
    _runOptimisticRegistryCommand(
      applyOverlay: (token) {
        _pendingClaimTokens.remove(key);
        _pendingRestoreTokens.remove(key);
        _pendingIgnoreTokens[key] = token;
        _deselectAndCancelIfSelected(deviceKey);
        return token;
      },
      runUnlocked: () => _ignoreTagUnlocked(deviceKey),
      clearOverlay: (token) {
        if (_pendingIgnoreTokens[key] == token) {
          _pendingIgnoreTokens.remove(key);
        }
      },
    );
  }

  Future<RegistryMutationResult> _restoreIgnoredTagUnlocked(
    String deviceKey,
  ) async {
    if (_disposed) {
      return RegistryMutationResult(
        committed: false,
        revision: _registry.revision,
        rejectedReason: 'disposed',
      );
    }
    final res = await _registry.execute(
      RestoreIgnoredTargetCommand(deviceKey: deviceKey),
    );
    if (_disposed) return res;
    if (res.committed) {
      _selectIfUnset(deviceKey);
    } else if (res.error != null) {
      _lastError = res.error!.message;
    }
    _safeNotify();
    return res;
  }

  Future<RegistryMutationResult> restoreIgnoredTagAsync(String deviceKey) =>
      _enqueueRegistryOp(() => _restoreIgnoredTagUnlocked(deviceKey));

  void restoreIgnoredTag(String deviceKey) {
    if (_disposed || !_isEffectivelyIgnored(deviceKey)) return;
    final key = _overlayKey(deviceKey);
    _runOptimisticRegistryCommand(
      applyOverlay: (token) {
        _pendingIgnoreTokens.remove(key);
        _pendingRestoreTokens[key] = token;
        _selectIfUnset(deviceKey);
        return token;
      },
      runUnlocked: () => _restoreIgnoredTagUnlocked(deviceKey),
      clearOverlay: (token) {
        if (_pendingRestoreTokens[key] == token) {
          _pendingRestoreTokens.remove(key);
        }
      },
    );
  }

  /// Explicitly forgets a remembered target (distinct from hiding/ignoring).
  Future<RegistryMutationResult> forgetTag(String deviceKey) =>
      _enqueueRegistryOp(() async {
        if (_disposed) {
          return RegistryMutationResult(
            committed: false,
            revision: _registry.revision,
            rejectedReason: 'disposed',
          );
        }
        final canonical = _overlayKey(deviceKey);
        final res = await _registry.execute(
          ForgetTargetCommand(deviceKey: deviceKey),
        );
        if (_disposed) return res;
        if (res.committed) {
          _transientConfigs.remove(deviceKey);
          _transientConfigs.remove(canonical);
          _deselectAndCancelIfSelected(canonical);
        } else if (res.error != null) {
          _lastError = res.error!.message;
        }
        _safeNotify();
        return res;
      });

  /// Sets or clears a user-assigned rename label on a remembered target.
  Future<RegistryMutationResult> renameTag(
    String deviceKey,
    String? label,
  ) => _enqueueRegistryOp(() async {
    if (_disposed) {
      return RegistryMutationResult(
        committed: false,
        revision: _registry.revision,
        rejectedReason: 'disposed',
      );
    }
    final res = await _registry.execute(
      RenameTargetCommand(deviceKey: deviceKey, label: label),
    );
    if (_disposed) return res;
    if (res.error != null) {
      _lastError = res.error!.message;
    }
    _safeNotify();
    return res;
  });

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
  }) async {
    if (_disposed) return null;
    bool currentlySelected() =>
        _selectedTargetId == deviceKey ||
        _selectedTargetId == _overlayKey(deviceKey);
    return _runner.probeTag(
      deviceKey: deviceKey,
      force: force,
      isIgnored: _isEffectivelyIgnored(deviceKey),
      isSelected: currentlySelected(),
      isStillSelected: currentlySelected,
      routePreference: routePreference,
    );
  }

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
  }) async {
    if (_disposed) {
      return frb_fleet.FleetClaimActionResult(
        hardwareKey: deviceKey.toLowerCase(),
        outcome: 'error',
        claimState: 'unclaimed',
        needsRebootAfterWrite: false,
        message: 'BLE controller has been disposed.',
      );
    }
    return _runner.claimDeviceSec2(
      deviceKey: deviceKey,
      displayName: displayName,
      firmwareVersion: firmwareVersion,
      routeKind: routeKind,
      sessionTtlMs: sessionTtlMs,
      jobId: jobId,
      nowMs: nowMs,
      routePreference: routePreference,
    );
  }

  Future<void> discoverLanTags({int timeoutMs = 1500}) =>
      _scanner.discoverLanTags(timeoutMs: timeoutMs);

  Future<RegistryMutationResult> _addLanEndpointUnlocked({
    required String host,
    int port = 2446,
    String? name,
  }) async {
    if (_disposed) {
      return RegistryMutationResult(
        committed: false,
        revision: _registry.revision,
        rejectedReason: 'disposed',
      );
    }
    final endpoint = LanEndpoint.tryParse(host, port);
    if (endpoint == null) {
      return RegistryMutationResult(
        committed: false,
        revision: _registry.revision,
        error: const RegistryError(
          code: RegistryErrorCode.invalidInput,
          message: 'Invalid LAN host or port',
        ),
      );
    }
    final key = 'lan:${endpoint.host}:${endpoint.port}';
    final res = await _registry.execute(
      SetManualLanEndpointCommand(endpoint: endpoint, name: name),
    );
    if (_disposed) return res;
    if (res.committed) {
      _selectedTargetId = key;
      _selectedFallbackTag = _registry.findProjectedTag(key);
      _lastError = null;
      if (!isUploading) {
        unawaited(probeTagByKey(key, force: true));
      }
    } else if (res.error != null) {
      _lastError = res.error!.message;
    }
    _safeNotify();
    return res;
  }

  /// Adds or updates a manual LAN endpoint preference (does not mark it online).
  Future<RegistryMutationResult> addLanEndpointAsync({
    required String host,
    int port = 2446,
    String? name,
  }) => _enqueueRegistryOp(
    () => _addLanEndpointUnlocked(host: host, port: port, name: name),
  );

  /// Adds or updates a manual LAN endpoint and returns `false` if invalid.
  bool addLanEndpoint({
    required String host,
    int port = 2446,
    String? name,
  }) {
    if (_disposed) return false;
    final endpoint = LanEndpoint.tryParse(host, port);
    if (endpoint == null) return false;
    final key = 'lan:${endpoint.host}:${endpoint.port}';
    _runOptimisticRegistryCommand(
      applyOverlay: (token) {
        _pendingLanEndpoints[key] = (token: token, endpoint: endpoint);
        _pendingIgnoreTokens.remove(key);
        _pendingClaimTokens[key] = token;
        _selectedTargetId = key;
        _selectedFallbackTag = frb_ble.DiscoveredDisplay(
          deviceKey: key,
          scanGeneration: BigInt.zero,
          localName: (name != null && name.trim().isNotEmpty)
              ? name.trim()
              : '${endpoint.host}:${endpoint.port}',
          rssi: null,
          hasMsd: false,
        );
        _lastError = null;
        return token;
      },
      runUnlocked: () =>
          _addLanEndpointUnlocked(host: host, port: port, name: name),
      clearOverlay: (token) {
        if (_pendingLanEndpoints[key]?.token == token) {
          _pendingLanEndpoints.remove(key);
        }
        if (_pendingClaimTokens[key] == token) {
          _pendingClaimTokens.remove(key);
        }
      },
    );
    return true;
  }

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
  }) async {
    final targetKey =
        deviceKeyOverride ?? selectedTag?.deviceKey;
    if (_disposed || targetKey == null) {
      return null;
    }
    return _runner.sendAfterRendezvous(
      deviceKey: targetKey,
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
  }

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
    if (_disposed) return null;
    final String? effectiveKey;
    if (deviceKeyOverride != null) {
      final projected = _registry.findProjectedTag(deviceKeyOverride);
      if (projected != null) {
        effectiveKey = projected.deviceKey;
      } else {
        final res = _registry.resolveTarget(deviceKeyOverride);
        if (res.status == TargetResolutionStatus.ambiguous ||
            res.status == TargetResolutionStatus.conflicted) {
          effectiveKey = deviceKeyOverride;
        } else {
          return null;
        }
      }
    } else {
      effectiveKey = selectedTag?.deviceKey;
    }
    if (effectiveKey == null) {
      return null;
    }
    _lastError = null;
    return _runner.sendUpload(
      deviceKey: effectiveKey,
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
      routePreference: routePreference,
    );
  }

  Future<void> cancelUpload({String? deviceKey}) async {
    if (deviceKey != null) {
      await _runner.cancelUpload(deviceKey: deviceKey);
      return;
    }
    await stopScan();
    await _runner.cancelUpload();
    if (!_disposed) {
      _status = BleAdapterStatus.ready;
      _safeNotify();
    }
  }

  Future<void> retireAll(
    String reason, {
    BleAdapterStatus? newStatus = BleAdapterStatus.ready,
  }) async {
    await stopScan();
    await _runner.retireAll(reason);
    if (!_disposed) {
      if (newStatus != null) {
        _status = newStatus;
      }
      _safeNotify();
    }
  }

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
    _disposed = true;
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
