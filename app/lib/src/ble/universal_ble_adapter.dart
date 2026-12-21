import 'dart:async';
import 'dart:convert';

import 'package:flutter/foundation.dart';
import 'package:flutter/services.dart';
import 'package:flutter_rust_bridge/flutter_rust_bridge_for_generated.dart';
import 'package:universal_ble/universal_ble.dart' as uble;

import '../rust/api.dart' as frb;
import '../rust/ble.dart' as frb_ble;
import 'device_registry.dart';
import 'device_registry_models.dart';
import 'remembered_device_store.dart';
import 'transport_runner.dart';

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
    TransportOwnerFencingChannel ownerFencingChannel =
        const MethodChannelTransportOwnerFencing(),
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
      pendingLanEndpointFor: (deviceKey) => _pendingLanEndpoints[deviceKey],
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
    );
  }

  static const int maxScansPer30s = 5;

  final BlePlatformDriver _driver;
  final bool simulated;
  final ExternalLibrary? externalLibrary;
  final DateTime Function() _clock;
  late final DeviceRegistry _registry;
  late final TransportRunner _runner;

  bool _disposed = false;
  bool _bound = false;
  BleAdapterStatus _status = BleAdapterStatus.ready;
  BigInt? _scanGeneration;
  final List<DateTime> _recentScanStarts = [];
  String? _selectedTargetId;
  frb_ble.BleDiscoveredTag? _selectedFallbackTag;
  static const MethodChannel _deviceStoreChannel = MethodChannel(
    'org.opendisplay.studio/device_store',
  );
  // Ephemeral probed configs for transient (non-remembered) tags only.
  final Map<String, frb_ble.BleProbedTagConfig> _transientConfigs = {};
  // Short-lived optimistic overlay for synchronous void UI callbacks (`claimTag`,
  // `ignoreTag`, `restoreIgnoredTag`, `addLanEndpoint`) while their underlying
  // durable commit is in-flight; cleared unconditionally when the commit settles.
  final Set<String> _pendingClaimedKeys = {};
  final Set<String> _pendingIgnoredKeys = {};
  final Set<String> _pendingRestoredKeys = {};
  final Map<String, LanEndpoint> _pendingLanEndpoints = {};
  Future<void> _pendingRegistryOps = Future<void>.value();
  String? _lastError;

  StreamSubscription<BleAdapterStatus>? _availSub;
  StreamSubscription<BlePlatformAdv>? _scanSub;

  DeviceRegistry get registry => _registry;
  TransportRunner get transportRunner => _runner;
  BigInt get ownerId => _runner.ownerId;
  RegistryStorageMode get storageMode => _registry.storageMode;
  DeviceStoreStatus get registryStatus => _registry.status;
  RegistryError? get registryError => _registry.lastError;
  BleAdapterStatus get status => _status;
  List<frb_ble.BleDiscoveredTag> get tags => _registry.projectedTags;
  List<frb_ble.BleDiscoveredTag> get visibleTags {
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
  List<frb_ble.BleDiscoveredTag> get ignoredTags => List.unmodifiable(
    _registry.projectedTags.where((tag) => _isEffectivelyIgnored(tag.deviceKey)),
  );
  bool _isEffectivelyIgnored(String deviceKey) {
    if (_pendingRestoredKeys.contains(deviceKey)) return false;
    if (_pendingClaimedKeys.contains(deviceKey)) return false;
    if (_pendingIgnoredKeys.contains(deviceKey)) return true;
    return _registry.isIgnored(deviceKey);
  }
  bool isClaimed(String deviceKey) {
    if (_pendingIgnoredKeys.contains(deviceKey)) return false;
    if (_pendingClaimedKeys.contains(deviceKey)) return true;
    return _registry.isClaimed(deviceKey);
  }
  bool isRemembered(String deviceKey) => _registry.isRemembered(deviceKey);
  bool isHeard(String deviceKey) => _registry.isHeard(deviceKey);
  bool isLanDevice(String deviceKey) =>
      _pendingLanEndpoints.containsKey(deviceKey) ||
      _registry.isLanDevice(deviceKey);
  LanEndpoint? lanEndpointFor(String deviceKey) =>
      _pendingLanEndpoints[deviceKey] ?? _registry.lanEndpointFor(deviceKey);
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
  frb_ble.BleDiscoveredTag? get selectedTag {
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
  frb_ble.BleProgressEvent? progressForDevice(String deviceKey) =>
      _runner.progressForDevice(deviceKey);
  frb_ble.BleSessionReport? reportForDevice(String deviceKey) =>
      _runner.reportForDevice(deviceKey);
  String? get activeUploadDeviceKey => _runner.activeUploadDeviceKey;
  bool get isProbing => _runner.isProbing;
  String? get probingDeviceKey => _runner.probingDeviceKey;
  frb_ble.BleProbedTagConfig? get selectedTagConfig {
    final sel = selectedTag;
    return sel == null ? null : cachedConfigFor(sel.deviceKey);
  }
  frb_ble.BleProbedTagConfig? cachedConfigFor(String deviceKey) =>
      _registry.cachedConfigFor(deviceKey) ?? _transientConfigs[deviceKey];
  frb_ble.BleSessionReport? get lastReport => _runner.lastReport;
  frb_ble.BleProgressEvent? get latestProgress => _runner.latestProgress;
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
        _safeNotify();
      }
    });
  }

  Future<BleAdapterStatus> startScan({bool requestPermissions = true}) async {
    await bind();
    if (_disposed) return BleAdapterStatus.error;

    final ready = await _driver.ensureReady(
      requestPermissions: requestPermissions,
    );
    if (_disposed) return BleAdapterStatus.error;
    if (ready != BleAdapterStatus.ready) {
      _status = ready;
      _lastError = 'BLE unavailable: ${ready.name}';
      _safeNotify();
      return ready;
    }

    await stopScan();
    if (_disposed) return BleAdapterStatus.error;

    await loadRememberedDevices();
    if (_disposed) return BleAdapterStatus.error;

    final now = _clock();
    _recentScanStarts.removeWhere(
      (t) => now.difference(t) >= const Duration(seconds: 30),
    );
    if (_recentScanStarts.length >= maxScansPer30s) {
      final oldest = _recentScanStarts.first;
      final waitSec =
          (30 - now.difference(oldest).inSeconds).clamp(1, 30);
      _lastError =
          'BLE scan paused briefly to respect Android OS discovery limits (try again in ${waitSec}s)';
      _safeNotify();
      return _status;
    }
    _recentScanStarts.add(now);

    final scanGen = frb.bleScanStart();
    _scanGeneration = scanGen;
    _registry.beginBleScan(scanGen);
    _status = BleAdapterStatus.scanning;
    _lastError = null;
    _safeNotify();

    // Capture scanGen when binding the callback so late results after stopScan are dropped.
    _scanSub = _driver.scanStream.listen((adv) {
      if (_disposed || _scanGeneration != scanGen) return;
      final res = frb.bleIngestAdvertisement(
        input: frb_ble.BleAdvInput(
          scanGeneration: scanGen,
          deviceKey: adv.deviceKey,
          localName: adv.localName,
          serviceUuids16: Uint16List.fromList(adv.serviceUuids16),
          manufacturerEntries: adv.manufacturerEntries,
          rssi: adv.rssi,
        ),
      );
      if (res.accepted) {
        final liveTags = frb.bleListDiscoveredTags();
        for (final tag in liveTags) {
          if (tag.deviceKey != adv.deviceKey &&
              tag.scanGeneration != scanGen) {
            continue;
          }
          _registry.recordBleObservation(
            scanGeneration: scanGen,
            deviceKey: tag.deviceKey,
            localName: tag.localName,
            rssi: tag.rssi,
            hasMsd: tag.hasMsd,
            batteryMv: tag.batteryMv,
            temperatureC: tag.temperatureC,
          );
        }
        if (_selectedTargetId == null) {
          final visible = visibleTags;
          if (visible.isNotEmpty) {
            _selectedTargetId = visible.first.deviceKey;
            _selectedFallbackTag = visible.first;
          }
        }
        _safeNotify();
      }
    });

    try {
      await _driver.startScan();
    } catch (err) {
      await stopScan();
      _status = BleAdapterStatus.error;
      _lastError = err.toString();
      _safeNotify();
    }
    return _status;
  }

  Future<void> stopScan() async {
    final gen = _scanGeneration;
    _scanGeneration = null;
    _registry.endBleScan(gen);
    if (gen != null && _bound) {
      frb.bleScanStop(scanGen: gen);
    }
    await _scanSub?.cancel();
    _scanSub = null;
    try {
      await _driver.stopScan();
    } catch (_) {}
    if (_status == BleAdapterStatus.scanning) {
      _status = BleAdapterStatus.ready;
      _safeNotify();
    }
  }

  void selectTag(frb_ble.BleDiscoveredTag tag, {bool autoProbe = true}) {
    if (_disposed) return;
    _selectedTargetId = tag.deviceKey;
    _selectedFallbackTag = tag;
    _lastError = null;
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
    if (isProbing) {
      unawaited(_runner.cancelInFlightProbe());
    }
    _safeNotify();
  }

  void _recordProbedConfig({
    required String deviceKey,
    required int expectedMembershipGeneration,
    required frb_ble.BleProbedTagConfig config,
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

  void _enqueueRegistryOp(Future<void> Function() op) {
    _pendingRegistryOps = _pendingRegistryOps.then((_) => op());
  }

  /// Loads persisted remembered targets and their probed configs.
  /// Single-flight: concurrent callers share the same in-flight future.
  Future<void> loadRememberedDevices() async {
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

  Future<RegistryMutationResult> claimTagAsync(String deviceKey) async {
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
      if (_selectedTargetId == null) {
        final found = _registry.findProjectedTag(deviceKey);
        if (found != null) {
          _selectedTargetId = found.deviceKey;
          _selectedFallbackTag = found;
        }
      }
      if (!isUploading && cachedConfigFor(deviceKey) == null) {
        unawaited(probeTagByKey(deviceKey));
      }
    } else if (res.error != null) {
      _lastError = res.error!.message;
    }
    _safeNotify();
    return res;
  }

  void claimTag(String deviceKey) {
    if (_disposed) return;
    _pendingIgnoredKeys.remove(deviceKey);
    _pendingRestoredKeys.remove(deviceKey);
    _pendingClaimedKeys.add(deviceKey);
    if (_selectedTargetId == null) {
      final found = _registry.findProjectedTag(deviceKey);
      if (found != null) {
        _selectedTargetId = found.deviceKey;
        _selectedFallbackTag = found;
      }
    }
    _safeNotify();
    _enqueueRegistryOp(() async {
      try {
        await claimTagAsync(deviceKey);
      } finally {
        _pendingClaimedKeys.remove(deviceKey);
        _safeNotify();
      }
    });
  }

  Future<RegistryMutationResult> ignoreTagAsync(String deviceKey) async {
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
      if (_selectedTargetId == deviceKey) {
        final visible = visibleTags;
        _selectedTargetId = visible.isNotEmpty ? visible.first.deviceKey : null;
        _selectedFallbackTag = visible.isNotEmpty ? visible.first : null;
        if (isProbing && probingDeviceKey == deviceKey) {
          unawaited(_runner.cancelInFlightProbe());
        }
      }
    } else if (res.error != null) {
      _lastError = res.error!.message;
    }
    _safeNotify();
    return res;
  }

  void ignoreTag(String deviceKey) {
    if (_disposed) return;
    _pendingClaimedKeys.remove(deviceKey);
    _pendingRestoredKeys.remove(deviceKey);
    _pendingIgnoredKeys.add(deviceKey);
    if (_selectedTargetId == deviceKey) {
      final visible = visibleTags;
      _selectedTargetId = visible.isNotEmpty ? visible.first.deviceKey : null;
      _selectedFallbackTag = visible.isNotEmpty ? visible.first : null;
      if (isProbing && probingDeviceKey == deviceKey) {
        unawaited(_runner.cancelInFlightProbe());
      }
    }
    _safeNotify();
    _enqueueRegistryOp(() async {
      try {
        await ignoreTagAsync(deviceKey);
      } finally {
        _pendingIgnoredKeys.remove(deviceKey);
        _safeNotify();
      }
    });
  }

  Future<RegistryMutationResult> restoreIgnoredTagAsync(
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
    if (res.committed && _selectedTargetId == null) {
      final found = _registry.findProjectedTag(deviceKey);
      if (found != null) {
        _selectedTargetId = found.deviceKey;
        _selectedFallbackTag = found;
      }
    } else if (res.error != null) {
      _lastError = res.error!.message;
    }
    _safeNotify();
    return res;
  }

  void restoreIgnoredTag(String deviceKey) {
    if (_disposed) return;
    if (!_isEffectivelyIgnored(deviceKey)) return;
    _pendingIgnoredKeys.remove(deviceKey);
    _pendingRestoredKeys.add(deviceKey);
    if (_selectedTargetId == null) {
      final found = _registry.findProjectedTag(deviceKey);
      if (found != null) {
        _selectedTargetId = found.deviceKey;
        _selectedFallbackTag = found;
      }
    }
    _safeNotify();
    _enqueueRegistryOp(() async {
      try {
        await restoreIgnoredTagAsync(deviceKey);
      } finally {
        _pendingRestoredKeys.remove(deviceKey);
        _safeNotify();
      }
    });
  }

  /// Explicitly forgets a remembered target (distinct from hiding/ignoring).
  Future<RegistryMutationResult> forgetTag(String deviceKey) async {
    if (_disposed) {
      return RegistryMutationResult(
        committed: false,
        revision: _registry.revision,
        rejectedReason: 'disposed',
      );
    }
    final res = await _registry.execute(ForgetTargetCommand(deviceKey: deviceKey));
    if (_disposed) return res;
    if (res.committed) {
      _transientConfigs.remove(deviceKey);
      if (_selectedTargetId == deviceKey) {
        final visible = visibleTags;
        _selectedTargetId = visible.isNotEmpty ? visible.first.deviceKey : null;
        _selectedFallbackTag = visible.isNotEmpty ? visible.first : null;
        if (isProbing && probingDeviceKey == deviceKey) {
          unawaited(_runner.cancelInFlightProbe());
        }
      }
    } else if (res.error != null) {
      _lastError = res.error!.message;
    }
    _safeNotify();
    return res;
  }

  /// Sets or clears a user-assigned rename label on a remembered target.
  Future<RegistryMutationResult> renameTag(
    String deviceKey,
    String? label,
  ) async {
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
  }

  Future<frb_ble.BleProbedTagConfig?> probeSelectedTag({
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

  Future<frb_ble.BleProbedTagConfig?> probeTagByKey(
    String deviceKey, {
    bool force = false,
    TransportRoutePreference routePreference = TransportRoutePreference.auto,
  }) async {
    if (_disposed) return null;
    return _runner.probeTag(
      deviceKey: deviceKey,
      force: force,
      isIgnored: _isEffectivelyIgnored(deviceKey),
      isSelected: _selectedTargetId == deviceKey,
      routePreference: routePreference,
    );
  }

  Future<void> discoverLanTags({int timeoutMs = 1500}) async {
    if (_disposed) return;
    await loadRememberedDevices();
    if (_disposed) return;
    final lanGen = _registry.beginLanDiscovery();
    var lockAcquired = false;
    try {
      try {
        lockAcquired =
            await _deviceStoreChannel.invokeMethod<bool>(
              'acquireMulticastLock',
            ) ??
            false;
      } catch (_) {}
      await bind();
      final found = await frb.lanDiscoverTags(timeoutMs: BigInt.from(timeoutMs));
      if (_disposed) return;
      var anyRecorded = false;
      for (final item in found) {
        final endpoint = LanEndpoint.tryParse(item.host, item.port);
        if (endpoint == null) continue;
        final recorded = _registry.recordLanObservation(
          lanGeneration: lanGen,
          deviceKey: item.deviceKey,
          endpoint: endpoint,
          localName: item.instanceName.isNotEmpty
              ? item.instanceName
              : '${item.host}:${item.port}',
        );
        if (recorded) anyRecorded = true;
      }
      if (anyRecorded) {
        if (_selectedTargetId == null) {
          final visible = visibleTags;
          if (visible.isNotEmpty) {
            _selectedTargetId = visible.first.deviceKey;
            _selectedFallbackTag = visible.first;
          }
        }
        _safeNotify();
      }
    } catch (_) {
      // mDNS discovery is best-effort alongside BLE.
    } finally {
      if (lockAcquired) {
        try {
          await _deviceStoreChannel.invokeMethod<void>('releaseMulticastLock');
        } catch (_) {}
      }
    }
  }

  /// Adds or updates a manual LAN endpoint preference (does not mark it online).
  Future<RegistryMutationResult> addLanEndpointAsync({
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
    _pendingLanEndpoints[key] = endpoint;
    _pendingIgnoredKeys.remove(key);
    _pendingClaimedKeys.add(key);
    _selectedTargetId = key;
    _selectedFallbackTag = frb_ble.BleDiscoveredTag(
      deviceKey: key,
      scanGeneration: BigInt.zero,
      localName: (name != null && name.trim().isNotEmpty)
          ? name.trim()
          : '${endpoint.host}:${endpoint.port}',
      rssi: null,
      hasMsd: false,
    );
    _lastError = null;
    _safeNotify();
    _enqueueRegistryOp(() async {
      try {
        await addLanEndpointAsync(host: host, port: port, name: name);
      } finally {
        _pendingLanEndpoints.remove(key);
        _pendingClaimedKeys.remove(key);
        _safeNotify();
      }
    });
    return true;
  }

  Future<void> discoverAndPrefetchConfigs({
    Duration scanDuration = const Duration(seconds: 15),
    bool requestPermissions = false,
  }) async {
    if (_disposed || isUploading) return;
    await loadRememberedDevices();
    if (_disposed || isUploading) return;
    final lanFuture = discoverLanTags();
    await startScan(requestPermissions: requestPermissions);
    if (_disposed) return;
    final myScanGen = _scanGeneration;

    if (_status == BleAdapterStatus.scanning) {
      await Future<void>.delayed(scanDuration);
      if (_disposed || _scanGeneration != myScanGen) return;
      await stopScan();
    }
    await lanFuture;
    if (_disposed || _scanGeneration != myScanGen) return;

    final keys = visibleTags.map((t) => t.deviceKey).toList(growable: false);
    for (final key in keys) {
      if (_disposed || isUploading || _scanGeneration != myScanGen) break;
      if (_isEffectivelyIgnored(key)) continue;
      if (!isHeard(key)) continue;
      if (cachedConfigFor(key) != null) continue;
      await probeTagByKey(key);
    }
  }

  /// Waits for a remote peer rendezvous without holding a physical target lease,
  /// then re-validates the OD-148 target binding on contact before uploading.
  Future<frb_ble.BleSessionReport?> sendAfterRendezvous({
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
  Future<frb_ble.BleSessionReport?> sendTestPattern({
    String? deviceKeyOverride,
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
    autoContrast: autoContrast,
    trigger: trigger,
    routePreference: TransportRoutePreference.auto,
  );

  /// Executes an upload with an explicit [routePreference] (`auto`, `ble`, or
  /// `lan`). Forced routes fail with a typed `route_unavailable` report rather
  /// than silently switching transports (`OD-149`).
  Future<frb_ble.BleSessionReport?> sendUploadWithRoute({
    String? deviceKeyOverride,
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
      autoContrast: autoContrast,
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
    unawaited(_availSub?.cancel());
    _availSub = null;
    // Start unified retirement WITHOUT prematurely releasing Rust owner leases;
    // leases are released only after disconnect/cleanup finishes (or by Android's
    // engine-independent TransportOwnerFencing hook if the isolate dies first).
    unawaited(close(reason: 'controller_disposed'));
    super.dispose();
  }
}
