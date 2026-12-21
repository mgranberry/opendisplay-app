import 'dart:async';
import 'dart:convert';

import 'package:flutter/foundation.dart';
import 'package:flutter/services.dart';
import 'package:flutter_rust_bridge/flutter_rust_bridge_for_generated.dart';
import 'package:universal_ble/universal_ble.dart' as uble;

import '../bridge/studio_bridge.dart';
import '../rust/api.dart' as frb;
import '../rust/ble.dart' as frb_ble;
import '../rust/lan.dart' as frb_lan;
import 'device_registry.dart';
import 'device_registry_models.dart';
import 'remembered_device_store.dart';

export 'device_registry.dart';
export 'device_registry_models.dart';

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
  Future<void> connect(String deviceKey) =>
      uble.UniversalBle.connect(deviceKey);

  @override
  Future<void> disconnect(String deviceKey) =>
      uble.UniversalBle.disconnect(deviceKey);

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

class _CancelledBleException implements Exception {
  const _CancelledBleException();
  @override
  String toString() => 'cancelled';
}

class _BusyBleException implements Exception {
  const _BusyBleException();
  @override
  String toString() => 'device busy';
}

class _UploadAttempt {
  bool cancelled = false;
  BigInt? jobId;
}

/// Bridges `universal_ble` (or a test `BlePlatformDriver`) to per-connection
/// Rust `BleLink` handles, keeping protocol state, retries, timeouts, and
/// image encoding in Rust with zero process-global session locks or sinks.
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
  }

  static const int maxScansPer30s = 5;

  final BlePlatformDriver _driver;
  final bool simulated;
  final ExternalLibrary? externalLibrary;
  final DateTime Function() _clock;
  late final DeviceRegistry _registry;

  bool _disposed = false;
  bool _bound = false;
  BigInt _ownerId = BigInt.zero;
  BleAdapterStatus _status = BleAdapterStatus.ready;
  BigInt? _scanGeneration;
  final List<DateTime> _recentScanStarts = [];
  final Set<String> _uncertainDeviceKeys = {};
  String _lastUploadTrigger = 'foreground';
  String _lastUploadTransport = 'ble';
  String? _selectedTargetId;
  frb_ble.BleDiscoveredTag? _selectedFallbackTag;
  BigInt? _activeJobId;
  String? _activeUploadDeviceKey;
  final Set<String> _uploadingDeviceKeys = {};
  final Map<String, _UploadAttempt> _activeAttempts = {};
  final Map<String, BigInt> _activeJobIdByDevice = {};
  final Map<String, frb_ble.BleProgressEvent> _progressByDevice = {};
  final Map<String, frb_ble.BleSessionReport> _reportByDevice = {};
  final Map<String, frb.BleLink> _activeLinks = {};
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
  bool _probing = false;
  String? _probingDeviceKey;
  BigInt? _probingJobId;
  Future<void>? _probeFuture;
  frb_ble.BleTimeoutBudget? _timeoutBudget;
  frb_ble.BleSessionReport? _lastReport;
  frb_ble.BleProgressEvent? _latestProgress;
  String? _lastError;

  StreamSubscription<BleAdapterStatus>? _availSub;
  StreamSubscription<BlePlatformAdv>? _scanSub;

  DeviceRegistry get registry => _registry;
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
      _uncertainDeviceKeys.contains(deviceKey);
  void acknowledgeUncertainUpload(String deviceKey) {
    if (_uncertainDeviceKeys.remove(deviceKey)) {
      _safeNotify();
    }
  }
  String? exportLastReportJson() {
    final report = _lastReport;
    if (report == null) return null;
    return const JsonEncoder.withIndent('  ').convert({
      'trigger': _lastUploadTrigger,
      'transport': _lastUploadTransport,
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
  bool get isUploading => _uploadingDeviceKeys.isNotEmpty;
  bool isUploadingDevice(String deviceKey) =>
      _uploadingDeviceKeys.contains(deviceKey);
  Set<String> get uploadingDeviceKeys => Set.unmodifiable(_uploadingDeviceKeys);
  frb_ble.BleProgressEvent? progressForDevice(String deviceKey) =>
      _progressByDevice[deviceKey];
  frb_ble.BleSessionReport? reportForDevice(String deviceKey) =>
      _reportByDevice[deviceKey];
  String? get activeUploadDeviceKey => _activeUploadDeviceKey;
  bool get isProbing => _probing;
  String? get probingDeviceKey => _probingDeviceKey;
  frb_ble.BleProbedTagConfig? get selectedTagConfig {
    final sel = selectedTag;
    return sel == null ? null : cachedConfigFor(sel.deviceKey);
  }
  frb_ble.BleProbedTagConfig? cachedConfigFor(String deviceKey) =>
      _registry.cachedConfigFor(deviceKey) ?? _transientConfigs[deviceKey];
  frb_ble.BleSessionReport? get lastReport => _lastReport;
  frb_ble.BleProgressEvent? get latestProgress => _latestProgress;
  String? get lastError => _lastError;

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

  /// Binds the Rust GATT command stream and adapter availability listener once.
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
      _budgetDuration(_timeoutBudget?.gattDisconnectMs, 3000);
  Duration get _cmdQueueDrainTimeout =>
      _budgetDuration(_timeoutBudget?.cmdQueueDrainMs, 4000);

  /// Safe to call repeatedly without creating duplicate listeners.
  Future<void> bind() async {
    if (_disposed || _bound) return;
    await ensureRustLibInitialized(externalLibrary: externalLibrary);
    if (_disposed || _bound) return;
    _bound = true;
    _ownerId = frb.bleAllocateOwnerId();
    _timeoutBudget = frb.bleTimeoutBudget();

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

  /// Opens a self-contained GATT connection + Rust [frb.BleLink] for
  /// [deviceKey] under a process-wide per-device lease, runs [run], and tears
  /// down every resource independently in `finally`.
  Future<T> _withBleLink<T>(
    String deviceKey,
    BigInt jobId,
    Future<T> Function(frb.BleLink link) run, {
    _UploadAttempt? attempt,
  }) async {
    if (_disposed ||
        (attempt?.cancelled ?? false) ||
        frb.isJobCancelled(jobId: jobId)) {
      throw const _CancelledBleException();
    }
    if (!frb.bleTryAcquireDeviceLease(
      deviceKey: deviceKey,
      ownerId: _ownerId,
      jobId: jobId,
    )) {
      throw const _BusyBleException();
    }

    StreamSubscription<bool>? connSub;
    StreamSubscription<Uint8List>? notifySub;
    StreamSubscription<frb_ble.BleTxCommand>? txSub;
    StreamSubscription<frb_ble.BleProgressEvent>? progressSub;
    frb.BleLink? link;
    BleDiscoveredCharInfo? charInfo;
    var established = false;
    var earlyDisconnected = false;
    var writeChain = Future<void>.value();

    void checkCancelledOrDisconnected() {
      if (_disposed ||
          (attempt?.cancelled ?? false) ||
          frb.isJobCancelled(jobId: jobId)) {
        throw const _CancelledBleException();
      }
      if (earlyDisconnected) {
        throw StateError('platform_disconnected');
      }
    }

    try {
      connSub = _driver.connectionStream(deviceKey).listen((connected) {
        if (connected) {
          established = true;
        } else if (established) {
          if (link != null && !link.isDisposed) {
            link.onDisconnected(reason: 'platform_disconnected');
          } else {
            earlyDisconnected = true;
          }
        }
      });

      await _driver.connect(deviceKey).timeout(_gattConnectTimeout);
      established = true;
      checkCancelledOrDisconnected();

      charInfo = await _driver
          .discoverOpenDisplayChar(deviceKey)
          .timeout(_gattDiscoverTimeout);
      checkCancelledOrDisconnected();

      int? attMtu;
      try {
        attMtu = await _driver
            .requestMtu(deviceKey, 512)
            .timeout(_gattMtuTimeout);
      } catch (_) {
        attMtu = null;
      }
      checkCancelledOrDisconnected();

      link = frb.BleLink.create(
        deviceKey: deviceKey,
        write: charInfo.write,
        writeWithoutResponse: charInfo.writeWithoutResponse,
        notify: charInfo.notify,
        attMtu: attMtu,
      );
      _activeLinks[deviceKey] = link;
      final activeLink = link;
      final activeChar = charInfo;

      // Strictly register notification listener BEFORE enabling notifications.
      notifySub = _driver
          .notificationStream(deviceKey, activeChar.characteristicUuid)
          .listen((data) {
            if (_disposed || activeLink.isDisposed) return;
            activeLink.onNotification(data: data);
          });

      await _driver
          .subscribeNotifications(
            deviceKey,
            activeChar.serviceUuid,
            activeChar.characteristicUuid,
          )
          .timeout(_gattSubscribeTimeout);
      checkCancelledOrDisconnected();

      txSub = activeLink.openTxStream().listen((tx) {
        writeChain = writeChain.then((_) async {
          if (_disposed ||
              activeLink.isDisposed ||
              frb.isJobCancelled(jobId: jobId)) {
            return;
          }
          try {
            await _driver
                .write(
                  deviceKey,
                  activeChar.serviceUuid,
                  activeChar.characteristicUuid,
                  Uint8List.fromList(tx.data),
                  withResponse: tx.withResponse,
                )
                .timeout(_gattWriteTimeout);
            if (!activeLink.isDisposed) {
              activeLink.onWriteComplete(writeToken: tx.writeToken);
            }
          } catch (err) {
            if (!activeLink.isDisposed) {
              activeLink.onWriteComplete(
                writeToken: tx.writeToken,
                error: err.toString(),
              );
            }
          }
        });
      });

      final capturedGen = _registry.membershipGenerationFor(deviceKey);
      progressSub = activeLink.openProgressStream().listen((ev) {
        if (_disposed || ev.jobId != jobId) return;
        _progressByDevice[deviceKey] = ev;
        _latestProgress = ev;
        final shouldSyncConfig =
            ev.stage != 'uploading' || cachedConfigFor(deviceKey) == null;
        if (shouldSyncConfig && ev.panelWidth > 0 && ev.panelHeight > 0) {
          final rustCached = frb.bleGetCachedTagConfig(deviceKey: deviceKey);
          if (rustCached != null && rustCached.panelWidth > 0) {
            _recordProbedConfig(
              deviceKey: deviceKey,
              expectedMembershipGeneration: capturedGen,
              config: rustCached,
            );
          }
        }
        _safeNotify();
      });

      return await run(activeLink);
    } finally {
      _activeLinks.remove(deviceKey);
      try {
        if (link != null && !link.isDisposed) {
          link.dispose();
        }
      } catch (_) {}
      try {
        unawaited(txSub?.cancel().catchError((_) {}));
      } catch (_) {}
      try {
        unawaited(progressSub?.cancel().catchError((_) {}));
      } catch (_) {}
      try {
        await notifySub?.cancel();
      } catch (_) {}
      try {
        await connSub?.cancel();
      } catch (_) {}
      try {
        await writeChain.timeout(_cmdQueueDrainTimeout, onTimeout: () {});
      } catch (_) {}
      if (charInfo != null) {
        try {
          await _driver
              .unsubscribe(
                deviceKey,
                charInfo.serviceUuid,
                charInfo.characteristicUuid,
              )
              .timeout(_gattDisconnectTimeout);
        } catch (_) {}
      }
      try {
        await _driver.disconnect(deviceKey).timeout(_gattDisconnectTimeout);
      } catch (_) {}
      try {
        frb.bleReleaseDeviceLease(
          deviceKey: deviceKey,
          ownerId: _ownerId,
          jobId: jobId,
        );
      } catch (_) {}
    }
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
    if (_probing) {
      unawaited(_cancelInFlightProbe());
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
        if (_probing && _probingDeviceKey == deviceKey) {
          unawaited(_cancelInFlightProbe());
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
      if (_probing && _probingDeviceKey == deviceKey) {
        unawaited(_cancelInFlightProbe());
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
        if (_probing && _probingDeviceKey == deviceKey) {
          unawaited(_cancelInFlightProbe());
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
  }) async {
    final tag = selectedTag;
    if (tag == null) return null;
    return probeTagByKey(tag.deviceKey, force: force);
  }

  Future<frb_ble.BleProbedTagConfig?> probeTagByKey(
    String deviceKey, {
    bool force = false,
  }) async {
    if (_disposed ||
        _uploadingDeviceKeys.contains(deviceKey) ||
        _isEffectivelyIgnored(deviceKey)) {
      return null;
    }
    if (!force && cachedConfigFor(deviceKey) != null) {
      return cachedConfigFor(deviceKey);
    }
    if (_probing) {
      if (_probingDeviceKey == deviceKey && _probeFuture != null) {
        await _probeFuture;
        return cachedConfigFor(deviceKey);
      }
      await _cancelInFlightProbe();
      if (_disposed ||
          _uploadingDeviceKeys.contains(deviceKey) ||
          _isEffectivelyIgnored(deviceKey)) {
        return null;
      }
    }

    final capturedGen = _registry.membershipGenerationFor(deviceKey);
    final capturedProfileRev =
        _registry.findRememberedTarget(deviceKey)?.profileRevision;

    final completer = Completer<void>();
    _probeFuture = completer.future;
    _probing = true;
    _probingDeviceKey = deviceKey;
    if (_selectedTargetId == deviceKey) {
      _lastError = null;
    }
    _safeNotify();

    try {
      await bind();
      final lanEndpoint = lanEndpointFor(deviceKey);
      if (lanEndpoint == null) {
        await stopScan();
      }
      if (_disposed ||
          _uploadingDeviceKeys.contains(deviceKey) ||
          _isEffectivelyIgnored(deviceKey)) {
        return null;
      }

      final jobId = frb.allocateJobId();
      _probingJobId = jobId;
      try {
        final cfg = lanEndpoint != null
            ? await frb.lanProbeTag(
                jobId: jobId,
                host: lanEndpoint.host,
                port: lanEndpoint.port,
                deviceKey: deviceKey,
              )
            : await _withBleLink(
                deviceKey,
                jobId,
                (link) => link.probe(jobId: jobId),
              );
        if (_disposed) return null;
        if (cfg.panelWidth > 0 && cfg.panelHeight > 0) {
          _recordProbedConfig(
            deviceKey: deviceKey,
            expectedMembershipGeneration: capturedGen,
            expectedProfileRevision: capturedProfileRev,
            config: cfg,
          );
        }
        return cfg;
      } finally {
        frb.releaseJobId(jobId: jobId);
      }
    } on _BusyBleException {
      return null;
    } on _CancelledBleException {
      return null;
    } catch (err) {
      if (!_disposed &&
          _selectedTargetId == deviceKey &&
          err.toString() != 'probe cancelled') {
        _lastError = err.toString();
      }
      return null;
    } finally {
      _probing = false;
      _probingDeviceKey = null;
      _probingJobId = null;
      _probeFuture = null;
      if (!completer.isCompleted) {
        completer.complete();
      }
      _safeNotify();
    }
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

  Future<void> _retireDevice(String deviceKey, String reason) async {
    final link = _activeLinks[deviceKey];
    if (link != null && !link.isDisposed) {
      link.onDisconnected(reason: reason);
    }
    try {
      await _driver.disconnect(deviceKey).timeout(_gattDisconnectTimeout);
    } catch (_) {}
  }

  Future<void> _cancelInFlightProbe() async {
    final jobId = _probingJobId;
    final probeKey = _probingDeviceKey;
    if (jobId != null && _bound) {
      frb.cancelUpload(jobId: jobId);
      if (probeKey != null) {
        await _retireDevice(probeKey, 'probe_superseded');
      }
    }
    final pending = _probeFuture;
    if (pending != null) {
      try {
        await pending;
      } catch (_) {}
    }
  }

  /// FFI buffer-lifetime contract:
  /// `encodedImage` (`Uint8List`) is copied synchronously across the FRB
  /// boundary into an owned Rust `Vec<u8>` when `bleRunUploadSession` or
  /// `lanRunUploadSession` is invoked, so caller mutations to the Dart list
  /// after the call starts do not alias native memory.
  frb_ble.BleSessionReport _syntheticReport({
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
      simulated: simulated,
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
  }) async {
    final tag = deviceKeyOverride != null
        ? _registry.findProjectedTag(deviceKeyOverride)
        : selectedTag;
    if (_disposed || tag == null) {
      return null;
    }
    if (_uploadingDeviceKeys.contains(tag.deviceKey)) {
      return _syntheticReport(
        jobId: BigInt.zero,
        deviceKey: tag.deviceKey,
        outcome: 'busy',
      );
    }
    final capturedGen = _registry.membershipGenerationFor(tag.deviceKey);
    final capturedProfileRev =
        _registry.findRememberedTarget(tag.deviceKey)?.profileRevision;
    final lanEndpoint = lanEndpointFor(tag.deviceKey);
    // Register a synchronously cancellable attempt BEFORE notifying listeners
    // or awaiting bind/stopScan so same-turn cancelUpload(deviceKey:) is never lost.
    final attempt = _UploadAttempt();
    _activeAttempts[tag.deviceKey] = attempt;
    _uploadingDeviceKeys.add(tag.deviceKey);
    _activeUploadDeviceKey = tag.deviceKey;
    _lastUploadTrigger = trigger;
    _lastUploadTransport = lanEndpoint != null ? 'lan' : 'ble';
    _latestProgress = null;
    _lastError = null;
    _safeNotify();

    BigInt? allocatedJobId;
    try {
      if (attempt.cancelled) throw const _CancelledBleException();
      if (_probing && _probingDeviceKey == tag.deviceKey) {
        await _cancelInFlightProbe();
        if (_disposed) return null;
        if (attempt.cancelled) throw const _CancelledBleException();
      }
      await bind();
      if (attempt.cancelled) throw const _CancelledBleException();
      if (lanEndpoint == null) {
        await stopScan();
      }
      if (_disposed) return null;
      if (attempt.cancelled) throw const _CancelledBleException();

      final jobId = frb.allocateJobId();
      allocatedJobId = jobId;
      attempt.jobId = jobId;
      _activeJobId = jobId;
      _activeJobIdByDevice[tag.deviceKey] = jobId;
      _progressByDevice.remove(tag.deviceKey);
      if (attempt.cancelled) {
        frb.cancelUpload(jobId: jobId);
        throw const _CancelledBleException();
      }

      final cached = cachedConfigFor(tag.deviceKey);
      final fallbackReport = (_lastReport != null &&
              _lastReport!.deviceKey == tag.deviceKey &&
              _lastReport!.panelWidth > 0)
          ? _lastReport
          : null;
      final knownWidth = cached?.panelWidth ?? fallbackReport?.panelWidth ?? 0;
      final knownHeight =
          cached?.panelHeight ?? fallbackReport?.panelHeight ?? 0;
      final knownScheme =
          cached?.colorSchemeWire ?? fallbackReport?.colorSchemeWire ?? 0xFF;

      final effectiveWire = colorSchemeWire != 0xFF ? colorSchemeWire : knownScheme;
      final report = lanEndpoint != null
          ? await frb.lanRunUploadSession(
              req: frb_lan.LanUploadRequest(
                jobId: jobId,
                host: lanEndpoint.host,
                port: lanEndpoint.port,
                deviceKey: tag.deviceKey,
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
            )
          : await _withBleLink(
              tag.deviceKey,
              jobId,
              (link) => link.runUpload(
                req: frb_ble.BleUploadSessionRequest(
                  jobId: jobId,
                  deviceKey: tag.deviceKey,
                  simulated: simulated,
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
                ),
              ),
              attempt: attempt,
            );
      if (_disposed) return null;
      _lastReport = report;
      _reportByDevice[tag.deviceKey] = report;
      if (report.outcome == 'uncertain') {
        _uncertainDeviceKeys.add(tag.deviceKey);
      } else {
        _uncertainDeviceKeys.remove(tag.deviceKey);
      }
      if (report.panelWidth > 0 && report.panelHeight > 0) {
        final rustCached = frb.bleGetCachedTagConfig(deviceKey: tag.deviceKey);
        if (rustCached != null && rustCached.panelWidth > 0) {
          _recordProbedConfig(
            deviceKey: tag.deviceKey,
            expectedMembershipGeneration: capturedGen,
            expectedProfileRevision: capturedProfileRev,
            config: rustCached,
          );
        } else {
          final prev = cachedConfigFor(tag.deviceKey);
          _recordProbedConfig(
            deviceKey: tag.deviceKey,
            expectedMembershipGeneration: capturedGen,
            expectedProfileRevision: capturedProfileRev,
            config: frb_ble.BleProbedTagConfig(
              deviceKey: tag.deviceKey,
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
          );
        }
      }
      _lastError = report.error;
      debugPrint(
        'BLE upload ${report.outcome} (${tag.deviceKey}): '
        'writes=${report.writes} retx=${report.retransmissions} '
        'transfer=${report.transferUs ~/ BigInt.from(1000)}ms '
        'refresh=${report.refreshUs ~/ BigInt.from(1000)}ms '
        'e2e=${report.e2EUs ~/ BigInt.from(1000)}ms'
        '${report.error != null ? " err=${report.error}" : ""}',
      );
      return report;
    } on _BusyBleException {
      return _syntheticReport(
        jobId: allocatedJobId ?? BigInt.zero,
        deviceKey: tag.deviceKey,
        outcome: 'busy',
      );
    } on _CancelledBleException {
      final report = _syntheticReport(
        jobId: allocatedJobId ?? BigInt.zero,
        deviceKey: tag.deviceKey,
        outcome: 'cancelled',
      );
      if (!_disposed) {
        _lastReport = report;
        _reportByDevice[tag.deviceKey] = report;
      }
      return report;
    } catch (err) {
      final msg = err.toString();
      debugPrint('BLE sendTestPattern error (${tag.deviceKey}): $msg');
      final report = _syntheticReport(
        jobId: allocatedJobId ?? BigInt.zero,
        deviceKey: tag.deviceKey,
        outcome: 'error',
        error: msg,
      );
      if (!_disposed) {
        _lastReport = report;
        _reportByDevice[tag.deviceKey] = report;
        _lastError = msg;
      }
      return report;
    } finally {
      if (allocatedJobId != null && _bound) {
        frb.releaseJobId(jobId: allocatedJobId);
      }
      if (identical(_activeAttempts[tag.deviceKey], attempt)) {
        _activeAttempts.remove(tag.deviceKey);
      }
      _uploadingDeviceKeys.remove(tag.deviceKey);
      final finishedJobId = _activeJobIdByDevice.remove(tag.deviceKey);
      _progressByDevice.remove(tag.deviceKey);
      if (_activeUploadDeviceKey == tag.deviceKey) {
        _activeUploadDeviceKey = _uploadingDeviceKeys.isEmpty
            ? null
            : _uploadingDeviceKeys.first;
      }
      if (_uploadingDeviceKeys.isEmpty) {
        _activeJobId = null;
      } else if (_activeJobId == finishedJobId) {
        _activeJobId = _activeJobIdByDevice.values.firstOrNull;
      }
      _safeNotify();
    }
  }

  Future<void> cancelUpload({String? deviceKey}) async {
    if (deviceKey != null) {
      final attempt = _activeAttempts[deviceKey];
      final jobId = attempt?.jobId ?? _activeJobIdByDevice[deviceKey];
      if (attempt == null && jobId == null && !_activeLinks.containsKey(deviceKey)) {
        // This controller owns no active attempt or link for deviceKey; never
        // issue an unrelated platform disconnect.
        return;
      }
      attempt?.cancelled = true;
      if (jobId != null && _bound) {
        frb.cancelUpload(jobId: jobId);
      }
      if (_activeLinks.containsKey(deviceKey)) {
        await _retireDevice(deviceKey, 'user_cancelled');
      }
      return;
    }
    for (final attempt in _activeAttempts.values) {
      attempt.cancelled = true;
    }
    for (final jobId in _activeJobIdByDevice.values.toList(growable: false)) {
      if (_bound) frb.cancelUpload(jobId: jobId);
    }
    final jobId = _activeJobId;
    if (jobId != null && _bound) {
      frb.cancelUpload(jobId: jobId);
    }
    await retireAll('user_cancelled', newStatus: BleAdapterStatus.ready);
  }

  Future<void> retireAll(
    String reason, {
    BleAdapterStatus? newStatus = BleAdapterStatus.ready,
  }) async {
    await stopScan();
    final active = _activeLinks.entries.toList(growable: false);
    for (final entry in active) {
      if (!entry.value.isDisposed) {
        entry.value.onDisconnected(reason: reason);
      }
      try {
        await _driver
            .disconnect(entry.key)
            .timeout(_gattDisconnectTimeout);
      } catch (_) {}
    }
    if (!_disposed) {
      if (newStatus != null) {
        _status = newStatus;
      }
      _safeNotify();
    }
  }

  void _safeNotify() {
    if (!_disposed) {
      notifyListeners();
    }
  }

  @override
  void dispose() {
    _disposed = true;
    for (final attempt in _activeAttempts.values) {
      attempt.cancelled = true;
    }
    if (_bound) {
      for (final jobId in _activeJobIdByDevice.values.toList(growable: false)) {
        frb.cancelUpload(jobId: jobId);
      }
      final activeId = _activeJobId;
      if (activeId != null) {
        frb.cancelUpload(jobId: activeId);
      }
      final probeId = _probingJobId;
      if (probeId != null) {
        frb.cancelUpload(jobId: probeId);
      }
      if (_ownerId > BigInt.zero) {
        frb.bleReleaseOwnerLeases(ownerId: _ownerId);
      }
    }
    unawaited(_availSub?.cancel());
    _availSub = null;
    unawaited(retireAll('controller_disposed', newStatus: null));
    super.dispose();
  }
}
