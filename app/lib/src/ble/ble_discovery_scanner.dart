// ignore_for_file: prefer_initializing_formals
import 'dart:async';
import 'dart:typed_data';

import 'package:flutter/services.dart';

import '../rust/api.dart' as frb;
import '../rust/ble.dart' as frb_ble;
import '../widgets/error_formatter.dart';
import 'universal_ble_adapter.dart';

/// Owns BLE scan subscription lifetime, Android OS scan rate limiting,
/// mDNS LAN discovery multicast locking, and `discoverAndPrefetchConfigs`
/// orchestration (`OD-161` Item 8).
///
/// Deliberately holds **no** tag selection state, **no** remembered-device
/// mutation authority, and **no** transport lease ownership: discovery events
/// record ephemeral observations only and report status/observation callbacks
/// to `BleBridgeController`.
class BleDiscoveryScanner {
  BleDiscoveryScanner({
    required BlePlatformDriver driver,
    required DeviceRegistry registry,
    required DateTime Function() clock,
    required MethodChannel deviceStoreChannel,
    required Future<void> Function() ensureBound,
    required Future<void> Function() loadRememberedDevices,
    required bool Function() isDisposed,
    required bool Function() isUploading,
    required bool Function(String deviceKey) isEffectivelyIgnored,
    required bool Function(String deviceKey) hasCachedConfig,
    required List<String> Function() visibleTagKeys,
    required Future<frb_ble.ProbedDisplayConfig?> Function(String deviceKey)
    probeTagByKey,
    bool Function(String? currentPrefetchKey)? isUserProbeActive,
    required void Function(BleAdapterStatus status, {String? error})
    onStatusChanged,
    required void Function() onObservationsChanged,
    void Function({
      required String deviceKey,
      required String hardwareId,
      VerifiedRouteBinding? route,
    })?
    onVerifiedAliasDiscovered,
    void Function(LanEndpoint endpoint)? onLanEndpointDiscovered,
  }) : _driver = driver,
       _registry = registry,
       _clock = clock,
       _deviceStoreChannel = deviceStoreChannel,
       _ensureBound = ensureBound,
       _loadRememberedDevices = loadRememberedDevices,
       _isDisposed = isDisposed,
       _isUploading = isUploading,
       _isEffectivelyIgnored = isEffectivelyIgnored,
       _hasCachedConfig = hasCachedConfig,
       _visibleTagKeys = visibleTagKeys,
       _probeTagByKey = probeTagByKey,
       _isUserProbeActive = isUserProbeActive,
       _onStatusChanged = onStatusChanged,
       _onObservationsChanged = onObservationsChanged,
       _onVerifiedAliasDiscovered = onVerifiedAliasDiscovered,
       _onLanEndpointDiscovered = onLanEndpointDiscovered;

  static const int maxScansPer30s = 5;

  final BlePlatformDriver _driver;
  final DeviceRegistry _registry;
  final DateTime Function() _clock;
  final MethodChannel _deviceStoreChannel;
  final Future<void> Function() _ensureBound;
  final Future<void> Function() _loadRememberedDevices;
  final bool Function() _isDisposed;
  final bool Function() _isUploading;
  final bool Function(String deviceKey) _isEffectivelyIgnored;
  final bool Function(String deviceKey) _hasCachedConfig;
  final List<String> Function() _visibleTagKeys;
  final Future<frb_ble.ProbedDisplayConfig?> Function(String deviceKey)
  _probeTagByKey;
  final bool Function(String? currentPrefetchKey)? _isUserProbeActive;
  final void Function(BleAdapterStatus status, {String? error})
  _onStatusChanged;
  final void Function() _onObservationsChanged;
  final void Function({
    required String deviceKey,
    required String hardwareId,
    VerifiedRouteBinding? route,
  })?
  _onVerifiedAliasDiscovered;
  final void Function(LanEndpoint endpoint)? _onLanEndpointDiscovered;

  BigInt? _scanGeneration;
  Future<void> _scanOpChain = Future<void>.value();
  final List<DateTime> _recentScanStarts = [];
  StreamSubscription<BlePlatformAdv>? _scanSub;
  bool _bound = false;
  BleAdapterStatus _status = BleAdapterStatus.ready;

  BigInt? get scanGeneration => _scanGeneration;
  BleAdapterStatus get status => _status;

  void syncStatus(BleAdapterStatus next) {
    _status = next;
  }

  Future<T> _enqueueScanOp<T>(Future<T> Function() op) {
    final completer = Completer<T>();
    _scanOpChain = _scanOpChain.catchError((_) {}).then((_) async {
      try {
        completer.complete(await op());
      } catch (err, st) {
        completer.completeError(err, st);
      }
    });
    return completer.future;
  }

  Future<BleAdapterStatus> startScan({bool requestPermissions = true}) =>
      _enqueueScanOp(
        () => _startScanSerialized(requestPermissions: requestPermissions),
      );

  Future<BleAdapterStatus> _startScanSerialized({
    required bool requestPermissions,
  }) async {
    await _ensureBound();
    _bound = true;
    if (_isDisposed()) return BleAdapterStatus.error;

    final ready = await _driver.ensureReady(
      requestPermissions: requestPermissions,
    );
    if (_isDisposed()) return BleAdapterStatus.error;
    if (ready != BleAdapterStatus.ready) {
      _status = ready;
      _onStatusChanged(ready, error: 'BLE unavailable: ${ready.name}');
      return ready;
    }

    await _stopActiveScanOnly();
    if (_isDisposed()) return BleAdapterStatus.error;

    await _loadRememberedDevices();
    if (_isDisposed()) return BleAdapterStatus.error;

    final now = _clock();
    _recentScanStarts.removeWhere(
      (t) => now.difference(t) >= const Duration(seconds: 30),
    );
    if (_recentScanStarts.length >= maxScansPer30s) {
      final oldest = _recentScanStarts.first;
      final waitSec = (30 - now.difference(oldest).inSeconds).clamp(1, 30);
      _onStatusChanged(
        _status,
        error:
            'BLE scan paused briefly to respect Android OS discovery limits (try again in ${waitSec}s)',
      );
      return _status;
    }
    _recentScanStarts.add(now);

    final scanGen = frb.bleScanStart();
    _scanGeneration = scanGen;
    _registry.beginBleScan(scanGen);
    _status = BleAdapterStatus.scanning;
    _onStatusChanged(_status, error: null);

    // Cancel any lingering subscription defensively before attaching a new one.
    await _scanSub?.cancel();
    // Capture scanGen when binding the callback so late results after stopScan are dropped.
    _scanSub = _driver.scanStream.listen((adv) {
      if (_isDisposed() || _scanGeneration != scanGen) return;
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
          if (tag.deviceKey != adv.deviceKey && tag.scanGeneration != scanGen) {
            continue;
          }
          final hardwareId = normalizeHardwareMac(tag.deviceKey);
          _registry.recordBleObservation(
            scanGeneration: scanGen,
            deviceKey: tag.deviceKey,
            localName: tag.localName,
            rssi: tag.rssi,
            hasMsd: tag.hasMsd,
            batteryMv: tag.batteryMv,
            temperatureC: tag.temperatureC,
            hardwareId: hardwareId,
          );
          if (hardwareId != null) {
            _onVerifiedAliasDiscovered?.call(
              deviceKey: tag.deviceKey,
              hardwareId: hardwareId,
              route: VerifiedRouteBinding(
                kind: RegistryRouteKind.ble,
                address: tag.deviceKey,
              ),
            );
          }
        }
        _onObservationsChanged();
      }
    });

    try {
      await _driver.startScan();
      if (_isDisposed()) {
        await _stopActiveScanOnly();
        return BleAdapterStatus.error;
      }
    } catch (err) {
      await _stopActiveScanOnly();
      _status = BleAdapterStatus.error;
      _onStatusChanged(
        _status,
        error: formatStudioError(err, context: 'ble.scan'),
      );
    }
    return _status;
  }

  Future<void> stopScan() => _enqueueScanOp(_stopActiveScanOnly);

  Future<void> _stopActiveScanOnly() async {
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
      _onStatusChanged(_status);
    }
  }

  Future<void> discoverLanTags({int timeoutMs = 1500}) async {
    if (_isDisposed()) return;
    await _loadRememberedDevices();
    if (_isDisposed()) return;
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
      await _ensureBound();
      _bound = true;
      final found = await frb.lanDiscoverTags(
        timeoutMs: BigInt.from(timeoutMs),
      );
      if (_isDisposed()) return;
      var anyRecorded = false;
      for (final item in found) {
        final endpoint = LanEndpoint.tryParse(
          item.host,
          item.port,
          linkClass: parseLanLinkClass(item.linkClass),
        );
        if (endpoint == null) continue;
        _onLanEndpointDiscovered?.call(endpoint);
        final hardwareId = normalizeHardwareMac(item.mac);
        final recorded = _registry.recordLanObservation(
          lanGeneration: lanGen,
          deviceKey: item.deviceKey,
          endpoint: endpoint,
          localName: item.instanceName.isNotEmpty
              ? item.instanceName
              : '${item.host}:${item.port}',
          hasMsd: item.hasMsd,
          batteryMv: item.batteryMv,
          temperatureC: item.temperatureC,
          hardwareId: hardwareId,
        );
        if (hardwareId != null) {
          _onVerifiedAliasDiscovered?.call(
            deviceKey: item.deviceKey,
            hardwareId: hardwareId,
            route: VerifiedRouteBinding(
              kind: RegistryRouteKind.lan,
              address: item.deviceKey,
              lanEndpoint: endpoint,
            ),
          );
        }
        if (recorded) anyRecorded = true;
      }
      if (anyRecorded) {
        _onObservationsChanged();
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

  Future<void> discoverAndPrefetchConfigs({
    Duration scanDuration = const Duration(seconds: 15),
    bool requestPermissions = false,
  }) async {
    if (_isDisposed() || _isUploading()) return;
    await _loadRememberedDevices();
    if (_isDisposed() || _isUploading()) return;
    final lanFuture = discoverLanTags();
    await startScan(requestPermissions: requestPermissions);
    if (_isDisposed()) return;
    final myScanGen = _scanGeneration;

    if (_status == BleAdapterStatus.scanning) {
      await Future<void>.delayed(scanDuration);
      if (_isDisposed() || _scanGeneration != myScanGen) return;
      await stopScan();
    }
    await lanFuture;
    // If a newer scan started while we were waiting, let that scan own prefetch.
    if (_isDisposed() ||
        (_scanGeneration != null && _scanGeneration != myScanGen)) {
      return;
    }

    final keys = _visibleTagKeys();
    for (final key in keys) {
      if (_isDisposed() ||
          _isUploading() ||
          (_scanGeneration != null && _scanGeneration != myScanGen) ||
          (_isUserProbeActive?.call(null) ?? false)) {
        break;
      }
      if (_isEffectivelyIgnored(key)) continue;
      if (!_registry.isHeard(key)) continue;
      if (_hasCachedConfig(key)) continue;
      await _probeTagByKey(key);
      // If a user selection initiated a probe for a different tag while our
      // background prefetch was awaiting `key`, yield immediately instead of
      // cancelling the user's explicit probe on the next iteration.
      if (_isUserProbeActive?.call(key) ?? false) {
        break;
      }
    }
  }

  Future<void> dispose() async {
    await stopScan();
  }
}
