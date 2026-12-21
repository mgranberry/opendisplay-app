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
import 'remembered_device_store.dart';

/// Validated LAN display endpoint (`host` non-empty, `port` in `1..65535`).
class LanEndpoint {
  final String host;
  final int port;

  const LanEndpoint._(this.host, this.port);

  static LanEndpoint? tryParse(String rawHost, int port) {
    final trimmed = rawHost.trim();
    if (trimmed.isEmpty || port < 1 || port > 65535) {
      return null;
    }
    return LanEndpoint._(trimmed, port);
  }
}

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

class _ActiveGattBinding {
  _ActiveGattBinding({
    required this.connectionId,
    required this.deviceKey,
    required this.epoch,
  });

  final BigInt connectionId;
  final String deviceKey;
  final int epoch;
  bool established = false;
  BigInt subscriptionId = BigInt.zero;
  String? serviceUuid;
  String? charUuid;
  StreamSubscription<bool>? connSub;
  StreamSubscription<Uint8List>? notifySub;

  Future<void> close(BlePlatformDriver driver) async {
    await notifySub?.cancel();
    notifySub = null;
    await connSub?.cancel();
    connSub = null;
    if (serviceUuid != null && charUuid != null) {
      try {
        await driver.unsubscribe(deviceKey, serviceUuid!, charUuid!);
      } catch (_) {}
    }
  }
}

/// Bridges `universal_ble` (or a test `BlePlatformDriver`) to Rust `od-bridge`
/// (`OD-104`), keeping protocol state, retries, timeouts, and encoding in Rust.
class BleBridgeController extends ChangeNotifier {
  BleBridgeController({
    required BlePlatformDriver driver,
    this.simulated = false,
    this.externalLibrary,
    RememberedDeviceStore? store,
    DateTime Function()? clock,
    // ignore: prefer_initializing_formals
  }) : _driver = driver,
       _store = store ?? (simulated ? null : MethodChannelRememberedDeviceStore()),
       _clock = clock ?? DateTime.now;

  static const int maxScansPer30s = 5;

  final BlePlatformDriver _driver;
  final bool simulated;
  final ExternalLibrary? externalLibrary;
  final RememberedDeviceStore? _store;
  final DateTime Function() _clock;

  bool _disposed = false;
  bool _bound = false;
  bool _rememberedLoaded = false;
  int _lifecycleEpoch = 0;
  BleAdapterStatus _status = BleAdapterStatus.ready;
  BigInt? _scanGeneration;
  List<frb_ble.BleDiscoveredTag> _tags = const [];
  final Map<String, frb_ble.BleDiscoveredTag> _rememberedTags = {};
  final Set<String> _heardInCurrentScan = {};
  final List<DateTime> _recentScanStarts = [];
  final Set<String> _uncertainDeviceKeys = {};
  String _lastUploadTrigger = 'foreground';
  String _lastUploadTransport = 'ble';
  frb_ble.BleDiscoveredTag? _selectedTag;
  BigInt? _channelId;
  BigInt? _activeJobId;
  String? _activeUploadDeviceKey;
  final Set<String> _uploadingDeviceKeys = {};
  final Map<String, BigInt> _activeJobIdByDevice = {};
  final Map<BigInt, String> _jobIdToDeviceKey = {};
  final Map<String, frb_ble.BleProgressEvent> _progressByDevice = {};
  final Map<String, frb_ble.BleSessionReport> _reportByDevice = {};
  final Map<String, Future<void>> _cmdQueuesByDevice = {};
  static const MethodChannel _deviceStoreChannel = MethodChannel(
    'org.opendisplay.studio/device_store',
  );
  final Map<String, LanEndpoint> _lanEndpoints = {};
  final Map<String, frb_ble.BleProbedTagConfig> _tagConfigs = {};
  final Set<String> _claimedDeviceKeys = {};
  final Set<String> _ignoredDeviceKeys = {};
  bool _probing = false;
  String? _probingDeviceKey;
  BigInt? _probingJobId;
  Future<void>? _probeFuture;
  Future<void>? _loadRememberedFuture;
  frb_ble.BleTimeoutBudget? _timeoutBudget;
  frb_ble.BleSessionReport? _lastReport;
  frb_ble.BleProgressEvent? _latestProgress;
  String? _lastError;

  StreamSubscription<BleAdapterStatus>? _availSub;
  StreamSubscription<BlePlatformAdv>? _scanSub;
  StreamSubscription<frb_ble.BleBridgeCommand>? _cmdSub;
  StreamSubscription<frb_ble.BleProgressEvent>? _progressSub;
  final Map<BigInt, _ActiveGattBinding> _bindings = {};

  BleAdapterStatus get status => _status;
  List<frb_ble.BleDiscoveredTag> get tags => _tags;
  List<frb_ble.BleDiscoveredTag> get visibleTags {
    final visible = _tags
        .where((tag) => !_ignoredDeviceKeys.contains(tag.deviceKey))
        .toList();
    visible.sort((a, b) {
      final aClaimed = _claimedDeviceKeys.contains(a.deviceKey) ? 0 : 1;
      final bClaimed = _claimedDeviceKeys.contains(b.deviceKey) ? 0 : 1;
      return aClaimed.compareTo(bClaimed);
    });
    return List.unmodifiable(visible);
  }
  List<frb_ble.BleDiscoveredTag> get ignoredTags => List.unmodifiable(
      _tags.where((tag) => _ignoredDeviceKeys.contains(tag.deviceKey)));
  bool isClaimed(String deviceKey) => _claimedDeviceKeys.contains(deviceKey);
  bool isHeard(String deviceKey) => _heardInCurrentScan.contains(deviceKey);
  bool isLanDevice(String deviceKey) => _lanEndpoints.containsKey(deviceKey);
  LanEndpoint? lanEndpointFor(String deviceKey) => _lanEndpoints[deviceKey];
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
  frb_ble.BleDiscoveredTag? get selectedTag => _selectedTag;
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
  frb_ble.BleProbedTagConfig? get selectedTagConfig =>
      _selectedTag == null ? null : _tagConfigs[_selectedTag!.deviceKey];
  frb_ble.BleProbedTagConfig? cachedConfigFor(String deviceKey) =>
      _tagConfigs[deviceKey];
  frb_ble.BleSessionReport? get lastReport => _lastReport;
  frb_ble.BleProgressEvent? get latestProgress => _latestProgress;
  String? get lastError => _lastError;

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
    _channelId = frb.bleAllocateChannelId();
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

    _subscribeBridgeStreams();
  }

  void _subscribeBridgeStreams() {
    final channelId = _channelId ?? BigInt.zero;
    _cmdSub = frb.bleOpenCommandChannel(channelId: channelId).listen((cmd) {
      if (_disposed) return;
      final key = cmd.deviceKey;
      final prev = _cmdQueuesByDevice[key] ?? Future<void>.value();
      _cmdQueuesByDevice[key] = prev.then((_) async {
        if (_disposed) return;
        try {
          await _handleRustCommand(cmd);
        } catch (err) {
          if (!_disposed) {
            _lastError = err.toString();
            _safeNotify();
          }
        }
      });
    });

    _progressSub = frb.bleOpenProgressChannel(channelId: channelId).listen((
      ev,
    ) {
      if (_disposed) return;
      final deviceKey = _jobIdToDeviceKey[ev.jobId];
      if (deviceKey == null) return;
      _progressByDevice[deviceKey] = ev;
      _latestProgress = ev;
      final shouldSyncConfig =
          ev.stage != 'uploading' || _tagConfigs[deviceKey] == null;
      if (shouldSyncConfig &&
          ev.panelWidth > 0 &&
          ev.panelHeight > 0) {
        final rustCached = frb.bleGetCachedTagConfig(deviceKey: deviceKey);
        if (rustCached != null && rustCached.panelWidth > 0) {
          _tagConfigs[deviceKey] = _mergeCachedConfig(
            _tagConfigs[deviceKey],
            rustCached,
          );
          _persistRememberedDevices();
        } else {
          final prev = _tagConfigs[deviceKey];
          _tagConfigs[deviceKey] = _mergeCachedConfig(
            prev,
            frb_ble.BleProbedTagConfig(
              deviceKey: deviceKey,
              configReadOk: true,
              panelWidth: ev.panelWidth,
              panelHeight: ev.panelHeight,
              colorSchemeWire: (prev != null && prev.panelWidth > 0)
                  ? prev.colorSchemeWire
                  : ev.colorSchemeWire,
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
          _persistRememberedDevices();
        }
      }
      _safeNotify();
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
    _heardInCurrentScan.removeWhere((k) => !isLanDevice(k));
    _tags = List.unmodifiable(_rememberedTags.values);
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
          _rememberedTags[tag.deviceKey] = tag;
          _heardInCurrentScan.add(tag.deviceKey);
        }
        _tags = List.unmodifiable(_rememberedTags.values);
        if (_selectedTag != null) {
          final updated = _rememberedTags[_selectedTag!.deviceKey];
          if (updated != null) {
            _selectedTag = updated;
          }
        } else {
          final visible = visibleTags;
          if (visible.isNotEmpty) {
            _selectedTag = visible.first;
          }
        }
        _persistRememberedDevices();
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
    _selectedTag = tag;
    _lastError = null;
    _safeNotify();
    if (autoProbe && !isUploading && _tagConfigs[tag.deviceKey] == null) {
      unawaited(probeSelectedTag());
    }
  }

  void clearSelectedTag() {
    if (_disposed || _selectedTag == null) return;
    _selectedTag = null;
    _lastError = null;
    if (_probing) {
      unawaited(_cancelInFlightProbe());
    }
    _safeNotify();
  }

  frb_ble.BleProbedTagConfig _mergeCachedConfig(
    frb_ble.BleProbedTagConfig? prev,
    frb_ble.BleProbedTagConfig next,
  ) {
    if (prev == null) return next;
    final keepPrevScheme = !next.configReadOk && prev.configReadOk;
    return frb_ble.BleProbedTagConfig(
      deviceKey: next.deviceKey,
      configReadOk: next.configReadOk || prev.configReadOk,
      panelWidth: next.panelWidth > 0 ? next.panelWidth : prev.panelWidth,
      panelHeight: next.panelHeight > 0 ? next.panelHeight : prev.panelHeight,
      colorSchemeWire: keepPrevScheme
          ? prev.colorSchemeWire
          : next.colorSchemeWire,
      hasCalibration: next.hasCalibration || prev.hasCalibration,
      driveModes: next.driveModes.isNotEmpty ? next.driveModes : prev.driveModes,
      friendlyName: (next.friendlyName?.isNotEmpty ?? false)
          ? next.friendlyName
          : prev.friendlyName,
      modelName: (next.modelName?.isNotEmpty ?? false)
          ? next.modelName
          : prev.modelName,
      manufacturerName: (next.manufacturerName?.isNotEmpty ?? false)
          ? next.manufacturerName
          : prev.manufacturerName,
      deviceLocation: (next.deviceLocation?.isNotEmpty ?? false)
          ? next.deviceLocation
          : prev.deviceLocation,
      activeWidthMm: next.activeWidthMm > 0
          ? next.activeWidthMm
          : prev.activeWidthMm,
      activeHeightMm: next.activeHeightMm > 0
          ? next.activeHeightMm
          : prev.activeHeightMm,
      screenDiagonalTenthsInch: next.screenDiagonalTenthsInch > 0
          ? next.screenDiagonalTenthsInch
          : prev.screenDiagonalTenthsInch,
      displayCount: next.displayCount > 0
          ? next.displayCount
          : prev.displayCount,
    );
  }

  /// Loads persisted claimed/unclaimed devices and their probed configs.
  /// Single-flight: concurrent callers share the same in-flight future.
  Future<void> loadRememberedDevices() {
    if (_disposed || _rememberedLoaded) {
      return _loadRememberedFuture ?? Future<void>.value();
    }
    return _loadRememberedFuture ??= _loadRememberedDevicesImpl().whenComplete(() {
      _loadRememberedFuture = null;
    });
  }

  Future<void> _loadRememberedDevicesImpl() async {
    if (_disposed || _rememberedLoaded) return;
    final store = _store;
    if (store == null) {
      _rememberedLoaded = true;
      return;
    }
    final raw = await store.loadJson();
    if (_disposed) return;
    _rememberedLoaded = true;
    if (raw == null || raw.isEmpty) return;

    try {
      final decoded = jsonDecode(raw);
      if (decoded is! Map<String, dynamic>) return;

      final claimed = decoded['claimed'];
      if (claimed is List) {
        for (final key in claimed) {
          if (key is String && key.isNotEmpty) {
            _claimedDeviceKeys.add(key);
          }
        }
      }

      final ignored = decoded['ignored'];
      if (ignored is List) {
        for (final key in ignored) {
          if (key is String && key.isNotEmpty) {
            _ignoredDeviceKeys.add(key);
          }
        }
      }

      final devices = decoded['devices'];
      if (devices is List) {
        for (final item in devices) {
          if (item is! Map<String, dynamic>) continue;
          final key = item['deviceKey'] as String?;
          if (key == null || key.isEmpty) continue;
          _rememberedTags.putIfAbsent(
            key,
            () => frb_ble.BleDiscoveredTag(
              deviceKey: key,
              scanGeneration: BigInt.zero,
              localName: item['localName'] as String?,
              rssi: null,
              hasMsd: item['hasMsd'] as bool? ?? false,
              batteryMv: (item['batteryMv'] as num?)?.toInt(),
              temperatureC: (item['temperatureC'] as num?)?.toInt(),
            ),
          );
          final lanHost = item['lanHost'] as String?;
          final lanPort = (item['lanPort'] as num?)?.toInt();
          if (lanHost != null && lanPort != null) {
            final endpoint = LanEndpoint.tryParse(lanHost, lanPort);
            if (endpoint != null) {
              _lanEndpoints[key] = endpoint;
            }
          }
          final cfgJson = item['config'];
          if (cfgJson is Map<String, dynamic> && !_tagConfigs.containsKey(key)) {
            final pw = (cfgJson['panelWidth'] as num?)?.toInt() ?? 0;
            final ph = (cfgJson['panelHeight'] as num?)?.toInt() ?? 0;
            if (pw > 0 && ph > 0) {
              final modesJson = cfgJson['driveModes'];
              final modes = <frb_ble.BleDriveMode>[];
              if (modesJson is List) {
                for (final m in modesJson) {
                  if (m is! Map<String, dynamic>) continue;
                  modes.add(
                    frb_ble.BleDriveMode(
                      modeIndex: (m['modeIndex'] as num?)?.toInt() ?? 0,
                      colorSchemeWire: (m['colorSchemeWire'] as num?)?.toInt() ?? 0,
                      passes: (m['passes'] as num?)?.toInt() ?? 1,
                      supported: m['supported'] as bool? ?? true,
                      name: m['name'] as String? ?? '',
                    ),
                  );
                }
              }
              _tagConfigs[key] = frb_ble.BleProbedTagConfig(
                deviceKey: key,
                configReadOk: cfgJson['configReadOk'] as bool? ?? true,
                panelWidth: pw,
                panelHeight: ph,
                colorSchemeWire: (cfgJson['colorSchemeWire'] as num?)?.toInt() ?? 0,
                hasCalibration: cfgJson['hasCalibration'] as bool? ?? false,
                driveModes: List.unmodifiable(modes),
                friendlyName: cfgJson['friendlyName'] as String?,
                modelName: cfgJson['modelName'] as String?,
                manufacturerName: cfgJson['manufacturerName'] as String?,
                deviceLocation: cfgJson['deviceLocation'] as String?,
                activeWidthMm: (cfgJson['activeWidthMm'] as num?)?.toInt() ?? 0,
                activeHeightMm: (cfgJson['activeHeightMm'] as num?)?.toInt() ?? 0,
                screenDiagonalTenthsInch:
                    (cfgJson['screenDiagonalTenthsInch'] as num?)?.toInt() ?? 0,
                displayCount: (cfgJson['displayCount'] as num?)?.toInt() ?? 0,
              );
            }
          }
        }
      }

      _tags = List.unmodifiable(_rememberedTags.values);
      if (_selectedTag == null) {
        final visible = visibleTags;
        if (visible.isNotEmpty) {
          _selectedTag = visible.first;
        }
      }
      _safeNotify();
    } catch (_) {
      // Ignore corrupt persisted cache.
    }
  }

  String? _lastPersistedJson;

  void _persistRememberedDevices() {
    final store = _store;
    if (_disposed || store == null) return;
    final payload = <String, dynamic>{
      'claimed': _claimedDeviceKeys.toList(growable: false),
      'ignored': _ignoredDeviceKeys.toList(growable: false),
      'devices': [
        for (final tag in _rememberedTags.values)
          <String, dynamic>{
            'deviceKey': tag.deviceKey,
            'localName': tag.localName,
            'hasMsd': tag.hasMsd,
            'batteryMv': tag.batteryMv,
            'temperatureC': tag.temperatureC,
            if (_lanEndpoints[tag.deviceKey] != null) ...{
              'lanHost': _lanEndpoints[tag.deviceKey]!.host,
              'lanPort': _lanEndpoints[tag.deviceKey]!.port,
            },
            if (_tagConfigs[tag.deviceKey] != null)
              'config': <String, dynamic>{
                'configReadOk': _tagConfigs[tag.deviceKey]!.configReadOk,
                'panelWidth': _tagConfigs[tag.deviceKey]!.panelWidth,
                'panelHeight': _tagConfigs[tag.deviceKey]!.panelHeight,
                'colorSchemeWire': _tagConfigs[tag.deviceKey]!.colorSchemeWire,
                'hasCalibration': _tagConfigs[tag.deviceKey]!.hasCalibration,
                'friendlyName': _tagConfigs[tag.deviceKey]!.friendlyName,
                'modelName': _tagConfigs[tag.deviceKey]!.modelName,
                'manufacturerName': _tagConfigs[tag.deviceKey]!.manufacturerName,
                'deviceLocation': _tagConfigs[tag.deviceKey]!.deviceLocation,
                'activeWidthMm': _tagConfigs[tag.deviceKey]!.activeWidthMm,
                'activeHeightMm': _tagConfigs[tag.deviceKey]!.activeHeightMm,
                'screenDiagonalTenthsInch':
                    _tagConfigs[tag.deviceKey]!.screenDiagonalTenthsInch,
                'displayCount': _tagConfigs[tag.deviceKey]!.displayCount,
                'driveModes': [
                  for (final m in _tagConfigs[tag.deviceKey]!.driveModes)
                    <String, dynamic>{
                      'modeIndex': m.modeIndex,
                      'colorSchemeWire': m.colorSchemeWire,
                      'passes': m.passes,
                      'supported': m.supported,
                      'name': m.name,
                    },
                ],
              },
          },
      ],
    };
    final encoded = jsonEncode(payload);
    if (encoded == _lastPersistedJson) return;
    _lastPersistedJson = encoded;
    unawaited(store.saveJson(encoded));
  }

  void claimTag(String deviceKey) {
    if (_disposed) return;
    _ignoredDeviceKeys.remove(deviceKey);
    _claimedDeviceKeys.add(deviceKey);
    if (_selectedTag == null) {
      for (final tag in _tags) {
        if (tag.deviceKey == deviceKey) {
          _selectedTag = tag;
          break;
        }
      }
    }
    _persistRememberedDevices();
    _safeNotify();
    if (!isUploading && _tagConfigs[deviceKey] == null) {
      unawaited(probeTagByKey(deviceKey));
    }
  }

  void ignoreTag(String deviceKey) {
    if (_disposed) return;
    _claimedDeviceKeys.remove(deviceKey);
    _ignoredDeviceKeys.add(deviceKey);
    if (_selectedTag?.deviceKey == deviceKey) {
      final visible = visibleTags;
      _selectedTag = visible.isNotEmpty ? visible.first : null;
      if (_probing && _probingDeviceKey == deviceKey) {
        unawaited(_cancelInFlightProbe());
      }
    }
    _persistRememberedDevices();
    _safeNotify();
  }

  void restoreIgnoredTag(String deviceKey) {
    if (_disposed) return;
    if (!_ignoredDeviceKeys.remove(deviceKey)) return;
    if (_selectedTag == null) {
      for (final tag in _tags) {
        if (tag.deviceKey == deviceKey) {
          _selectedTag = tag;
          break;
        }
      }
    }
    _persistRememberedDevices();
    _safeNotify();
  }

  Future<frb_ble.BleProbedTagConfig?> probeSelectedTag({
    bool force = false,
  }) async {
    final tag = _selectedTag;
    if (tag == null) return null;
    return probeTagByKey(tag.deviceKey, force: force);
  }

  Future<frb_ble.BleProbedTagConfig?> probeTagByKey(
    String deviceKey, {
    bool force = false,
  }) async {
    if (_disposed ||
        _uploadingDeviceKeys.contains(deviceKey) ||
        _ignoredDeviceKeys.contains(deviceKey)) {
      return null;
    }
    if (!force && _tagConfigs[deviceKey] != null) {
      return _tagConfigs[deviceKey];
    }
    if (_probing) {
      if (_probingDeviceKey == deviceKey && _probeFuture != null) {
        await _probeFuture;
        return _tagConfigs[deviceKey];
      }
      await _cancelInFlightProbe();
      if (_disposed ||
        _uploadingDeviceKeys.contains(deviceKey) ||
        _ignoredDeviceKeys.contains(deviceKey)) {
        return null;
      }
    }

    final completer = Completer<void>();
    _probeFuture = completer.future;
    _probing = true;
    _probingDeviceKey = deviceKey;
    if (_selectedTag?.deviceKey == deviceKey) {
      _lastError = null;
    }
    _safeNotify();

    try {
      await bind();
      final lanEndpoint = _lanEndpoints[deviceKey];
      if (lanEndpoint == null) {
        await stopScan();
        await (_cmdQueuesByDevice[deviceKey] ?? Future<void>.value());
      }
      if (_disposed ||
          _uploadingDeviceKeys.contains(deviceKey) ||
          _ignoredDeviceKeys.contains(deviceKey)) {
        return null;
      }

      final jobId = frb.allocateJobId();
      _probingJobId = jobId;
      final cfg = lanEndpoint != null
          ? await frb.lanProbeTag(
              jobId: jobId,
              host: lanEndpoint.host,
              port: lanEndpoint.port,
              deviceKey: deviceKey,
            )
          : await frb.bleProbeTag(
              channelId: _channelId ?? BigInt.zero,
              jobId: jobId,
              deviceKey: deviceKey,
            );
      if (_disposed) return null;
      if (cfg.panelWidth > 0 && cfg.panelHeight > 0) {
        _tagConfigs[deviceKey] = _mergeCachedConfig(_tagConfigs[deviceKey], cfg);
        _persistRememberedDevices();
      }
      return cfg;
    } catch (err) {
      if (!_disposed &&
          _selectedTag?.deviceKey == deviceKey &&
          err.toString() != 'probe cancelled') {
        _lastError = err.toString();
      }
      return null;
    } finally {
      await Future<void>.delayed(const Duration(milliseconds: 50));
      await (_cmdQueuesByDevice[deviceKey] ?? Future<void>.value()).timeout(
        _cmdQueueDrainTimeout,
        onTimeout: () {},
      );
      if (_lanEndpoints[deviceKey] == null) {
        await _ensureDisconnected(deviceKey);
      }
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
      for (final item in found) {
        final endpoint = LanEndpoint.tryParse(item.host, item.port);
        if (endpoint == null) continue;
        _lanEndpoints[item.deviceKey] = endpoint;
        final tag = frb_ble.BleDiscoveredTag(
          deviceKey: item.deviceKey,
          scanGeneration: BigInt.zero,
          localName: item.instanceName.isNotEmpty
              ? item.instanceName
              : '${item.host}:${item.port}',
          rssi: null,
          hasMsd: false,
        );
        _rememberedTags[item.deviceKey] = tag;
        _heardInCurrentScan.add(item.deviceKey);
      }
      if (found.isNotEmpty) {
        _tags = List.unmodifiable(_rememberedTags.values);
        if (_selectedTag == null) {
          final visible = visibleTags;
          if (visible.isNotEmpty) {
            _selectedTag = visible.first;
          }
        }
        _persistRememberedDevices();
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
    _lanEndpoints[key] = endpoint;
    final tag = frb_ble.BleDiscoveredTag(
      deviceKey: key,
      scanGeneration: BigInt.zero,
      localName: (name != null && name.trim().isNotEmpty)
          ? name.trim()
          : '${endpoint.host}:${endpoint.port}',
      rssi: null,
      hasMsd: false,
    );
    _rememberedTags[key] = tag;
    _heardInCurrentScan.add(key);
    _ignoredDeviceKeys.remove(key);
    _claimedDeviceKeys.add(key);
    _tags = List.unmodifiable(_rememberedTags.values);
    _selectedTag = tag;
    _lastError = null;
    _persistRememberedDevices();
    _safeNotify();
    if (!isUploading) {
      unawaited(probeTagByKey(key, force: true));
    }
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
      if (_ignoredDeviceKeys.contains(key)) continue;
      if (!_heardInCurrentScan.contains(key)) continue;
      if (_tagConfigs[key] != null) continue;
      await probeTagByKey(key);
    }
  }

  Future<void> _cancelInFlightProbe() async {
    final jobId = _probingJobId;
    if (jobId != null && _bound) {
      frb.cancelUpload(jobId: jobId);
      await retireAll('probe_superseded');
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
        ? _rememberedTags[deviceKeyOverride]
        : _selectedTag;
    if (_disposed ||
        tag == null ||
        _uploadingDeviceKeys.contains(tag.deviceKey)) {
      return null;
    }
    final lanEndpoint = _lanEndpoints[tag.deviceKey];
    // Mark this device uploading synchronously before the first await so
    // double-taps on the same tag cannot re-enter, while distinct tags can run
    // concurrently.
    _uploadingDeviceKeys.add(tag.deviceKey);
    _activeUploadDeviceKey = tag.deviceKey;
    _lastUploadTrigger = trigger;
    _lastUploadTransport = lanEndpoint != null ? 'lan' : 'ble';
    _latestProgress = null;
    _lastError = null;
    _safeNotify();

    try {
      if (_probing) {
        await _cancelInFlightProbe();
        if (_disposed) return null;
      }
      await bind();
      if (lanEndpoint == null) {
        await stopScan();
        await (_cmdQueuesByDevice[tag.deviceKey] ?? Future<void>.value());
      }
      if (_disposed) return null;

      final jobId = frb.allocateJobId();
      _activeJobId = jobId;
      _activeJobIdByDevice[tag.deviceKey] = jobId;
      _jobIdToDeviceKey[jobId] = tag.deviceKey;
      _progressByDevice.remove(tag.deviceKey);

      final cached = _tagConfigs[tag.deviceKey];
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
          : await frb.bleRunUploadSession(
              req: frb_ble.BleUploadSessionRequest(
                channelId: _channelId ?? BigInt.zero,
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
          _tagConfigs[tag.deviceKey] = _mergeCachedConfig(
            _tagConfigs[tag.deviceKey],
            rustCached,
          );
          _persistRememberedDevices();
        } else {
          final prev = _tagConfigs[tag.deviceKey];
          _tagConfigs[tag.deviceKey] = _mergeCachedConfig(
            prev,
            frb_ble.BleProbedTagConfig(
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
          _persistRememberedDevices();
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
    } catch (err) {
      final msg = err.toString();
      debugPrint('BLE sendTestPattern error (${tag.deviceKey}): $msg');
      final isBenignContention =
          trigger != 'foreground' && msg.contains('already in progress');
      if (!_disposed && !isBenignContention) {
        _lastError = msg;
      }
      return null;
    } finally {
      // Allow any final Rust disconnect command to enqueue and finish on Android
      // for this device without disturbing concurrent sessions on other tags.
      await Future<void>.delayed(const Duration(milliseconds: 50));
      await (_cmdQueuesByDevice[tag.deviceKey] ?? Future<void>.value()).timeout(
        _cmdQueueDrainTimeout,
        onTimeout: () {},
      );
      if (lanEndpoint == null) {
        await _ensureDisconnected(tag.deviceKey);
      }
      _uploadingDeviceKeys.remove(tag.deviceKey);
      final finishedJobId = _activeJobIdByDevice.remove(tag.deviceKey);
      if (finishedJobId != null) {
        _jobIdToDeviceKey.remove(finishedJobId);
      }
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
      final jobId = _activeJobIdByDevice[deviceKey];
      if (jobId != null) {
        frb.cancelUpload(jobId: jobId);
      }
      return;
    }
    for (final jobId in _activeJobIdByDevice.values.toList(growable: false)) {
      frb.cancelUpload(jobId: jobId);
    }
    final jobId = _activeJobId;
    if (jobId != null) {
      frb.cancelUpload(jobId: jobId);
    }
    await retireAll('user_cancelled', newStatus: BleAdapterStatus.ready);
  }

  Future<void> retireAll(
    String reason, {
    BleAdapterStatus? newStatus = BleAdapterStatus.ready,
  }) async {
    _lifecycleEpoch += 1;
    await stopScan();
    final active = _bindings.values.toList(growable: false);
    _bindings.clear();
    for (final b in active) {
      await b.close(_driver);
      try {
        await _driver
            .disconnect(b.deviceKey)
            .timeout(_gattDisconnectTimeout);
      } catch (_) {}
    }
    if (_bound) {
      final ch = _channelId;
      if (ch != null) {
        frb.bleRetireChannel(channelId: ch, reason: reason);
      } else {
        frb.bleRetireAll(reason: reason);
      }
    }
    if (!_disposed) {
      if (newStatus != null) {
        _status = newStatus;
      }
      _safeNotify();
    }
  }

  Future<void> _handleRustCommand(frb_ble.BleBridgeCommand cmd) async {
    final epoch = _lifecycleEpoch;
    switch (cmd.kind) {
      case 'connect':
        final binding = _ActiveGattBinding(
          connectionId: cmd.connectionId,
          deviceKey: cmd.deviceKey,
          epoch: epoch,
        );
        _bindings[cmd.connectionId] = binding;
        binding.connSub = _driver.connectionStream(cmd.deviceKey).listen((
          connected,
        ) {
          if (_disposed ||
              epoch != _lifecycleEpoch ||
              _bindings[cmd.connectionId] != binding) {
            return;
          }
          if (connected) {
            binding.established = true;
          } else if (binding.established) {
            unawaited(_cleanupBinding(cmd.connectionId));
            frb.bleOnDisconnected(
              connectionId: cmd.connectionId,
              reason: 'platform_disconnected',
            );
          }
        });
        try {
          await _driver
              .connect(cmd.deviceKey)
              .timeout(_gattConnectTimeout);
          if (_disposed ||
              epoch != _lifecycleEpoch ||
              _bindings[cmd.connectionId] != binding) {
            return;
          }
          binding.established = true;
          frb.bleOnConnected(connectionId: cmd.connectionId);
        } catch (err) {
          final stillPresent = _bindings.containsKey(cmd.connectionId);
          await _cleanupBinding(cmd.connectionId);
          if (!_disposed && epoch == _lifecycleEpoch && stillPresent) {
            frb.bleOnGattError(
              connectionId: cmd.connectionId,
              reason: err.toString(),
            );
          }
        }
        break;

      case 'discover_and_subscribe':
        final binding = _bindings[cmd.connectionId];
        if (binding == null || binding.epoch != epoch) return;
        binding.subscriptionId = cmd.subscriptionId;
        try {
          final charInfo = await _driver
              .discoverOpenDisplayChar(cmd.deviceKey)
              .timeout(_gattDiscoverTimeout);
          if (_disposed ||
              epoch != _lifecycleEpoch ||
              _bindings[cmd.connectionId] != binding) {
            return;
          }
          binding.serviceUuid = charInfo.serviceUuid;
          binding.charUuid = charInfo.characteristicUuid;

          // Strictly register listener BEFORE enabling GATT notifications.
          final subId = cmd.subscriptionId;
          binding.notifySub = _driver
              .notificationStream(cmd.deviceKey, charInfo.characteristicUuid)
              .listen((data) {
                if (_disposed ||
                    epoch != _lifecycleEpoch ||
                    _bindings[cmd.connectionId] != binding ||
                    binding.subscriptionId != subId) {
                  return;
                }
                frb.bleOnNotification(
                  connectionId: cmd.connectionId,
                  subscriptionId: subId,
                  data: data,
                );
              });

          final attMtu = await _driver
              .requestMtu(cmd.deviceKey, cmd.requestedMtu)
              .timeout(_gattMtuTimeout);
          if (_disposed ||
              epoch != _lifecycleEpoch ||
              _bindings[cmd.connectionId] != binding) {
            return;
          }
          await _driver
              .subscribeNotifications(
                cmd.deviceKey,
                charInfo.serviceUuid,
                charInfo.characteristicUuid,
              )
              .timeout(_gattSubscribeTimeout);
          if (_disposed ||
              epoch != _lifecycleEpoch ||
              _bindings[cmd.connectionId] != binding) {
            return;
          }

          frb.bleOnGattReady(
            connectionId: cmd.connectionId,
            subscriptionId: subId,
            write: charInfo.write,
            writeWithoutResponse: charInfo.writeWithoutResponse,
            notify: charInfo.notify,
            attMtu: attMtu,
          );
        } catch (err) {
          final stillPresent = _bindings.containsKey(cmd.connectionId);
          await _cleanupBinding(cmd.connectionId);
          if (!_disposed && epoch == _lifecycleEpoch && stillPresent) {
            frb.bleOnGattError(
              connectionId: cmd.connectionId,
              reason: err.toString(),
            );
          }
        }
        break;

      case 'write':
        final binding = _bindings[cmd.connectionId];
        if (binding == null ||
            binding.epoch != epoch ||
            binding.serviceUuid == null ||
            binding.charUuid == null) {
          if (!_disposed && epoch == _lifecycleEpoch) {
            frb.bleOnWriteComplete(
              connectionId: cmd.connectionId,
              writeToken: cmd.writeToken,
              error: 'gatt_not_ready',
            );
          }
          return;
        }
        try {
          await _driver
              .write(
                cmd.deviceKey,
                binding.serviceUuid!,
                binding.charUuid!,
                cmd.data,
                withResponse: cmd.withResponse,
              )
              .timeout(_gattWriteTimeout);
          if (_disposed || epoch != _lifecycleEpoch) return;
          frb.bleOnWriteComplete(
            connectionId: cmd.connectionId,
            writeToken: cmd.writeToken,
          );
        } catch (err) {
          if (_disposed || epoch != _lifecycleEpoch) return;
          frb.bleOnWriteComplete(
            connectionId: cmd.connectionId,
            writeToken: cmd.writeToken,
            error: err.toString(),
          );
        }
        break;

      case 'disconnect':
        await _cleanupBinding(cmd.connectionId);
        try {
          await _driver
              .disconnect(cmd.deviceKey)
              .timeout(_gattDisconnectTimeout);
          await _driver
              .connectionStream(cmd.deviceKey)
              .firstWhere((connected) => !connected)
              .timeout(const Duration(milliseconds: 400));
        } catch (_) {}
        break;
    }
  }

  Future<void> _ensureDisconnected(String deviceKey) async {
    final matchingIds = _bindings.entries
        .where((e) => e.value.deviceKey == deviceKey)
        .map((e) => e.key)
        .toList(growable: false);
    for (final id in matchingIds) {
      await _cleanupBinding(id);
    }
    try {
      await _driver.disconnect(deviceKey).timeout(_gattDisconnectTimeout);
    } catch (_) {}
  }

  Future<void> _cleanupBinding(BigInt connectionId) async {
    final binding = _bindings.remove(connectionId);
    if (binding != null) {
      await binding.close(_driver);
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
    final activeId = _activeJobId;
    if (activeId != null && _bound) {
      frb.cancelUpload(jobId: activeId);
    }
    final probeId = _probingJobId;
    if (probeId != null && _bound) {
      frb.cancelUpload(jobId: probeId);
    }
    unawaited(_availSub?.cancel());
    _availSub = null;
    unawaited(_cmdSub?.cancel());
    _cmdSub = null;
    unawaited(_progressSub?.cancel());
    _progressSub = null;
    final ch = _channelId;
    if (_bound && ch != null) {
      frb.bleCloseChannel(channelId: ch);
    } else {
      unawaited(retireAll('controller_disposed', newStatus: null));
    }
    super.dispose();
  }
}
