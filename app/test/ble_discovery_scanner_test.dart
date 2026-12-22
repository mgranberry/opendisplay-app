import 'dart:async';
import 'dart:io';

import 'package:flutter_rust_bridge/flutter_rust_bridge_for_generated.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:opendisplay_studio/src/ble/remembered_device_store.dart';
import 'package:opendisplay_studio/src/ble/universal_ble_adapter.dart';
import 'package:opendisplay_studio/src/rust/ble.dart' as frb_ble;

ExternalLibrary? _locateBridgeLib() {
  for (final path in const [
    '../target/debug/libod_bridge.so',
    'target/debug/libod_bridge.so',
  ]) {
    if (File(path).existsSync()) {
      return ExternalLibrary.open(File(path).absolute.path);
    }
  }
  return null;
}

class _ScannerTestDriver implements BlePlatformDriver {
  final _availCtrl = StreamController<BleAdapterStatus>.broadcast();
  final _scanCtrl = StreamController<BlePlatformAdv>.broadcast();
  final _connCtrls = <String, StreamController<bool>>{};
  final _notifyCtrls = <String, StreamController<Uint8List>>{};
  final Map<String, Completer<void>> connectGates = {};
  final List<String> connectedOrder = [];
  int stopScanCalls = 0;

  void emitAdv(String deviceKey, {String? name, int rssi = -55}) {
    _scanCtrl.add(
      BlePlatformAdv(
        deviceKey: deviceKey,
        localName: name,
        serviceUuids16: const [0x2446],
        rssi: rssi,
      ),
    );
  }

  @override
  Stream<BleAdapterStatus> get availabilityStream => _availCtrl.stream;

  @override
  Stream<BlePlatformAdv> get scanStream => _scanCtrl.stream;

  @override
  Stream<bool> connectionStream(String deviceKey) =>
      _connCtrls.putIfAbsent(deviceKey, StreamController<bool>.broadcast).stream;

  @override
  Stream<Uint8List> notificationStream(String deviceKey, String charUuid) =>
      _notifyCtrls
          .putIfAbsent(deviceKey, StreamController<Uint8List>.broadcast)
          .stream;

  @override
  Future<BleAdapterStatus> ensureReady({bool requestPermissions = true}) async =>
      BleAdapterStatus.ready;

  @override
  Future<void> startScan() async {}

  @override
  Future<void> stopScan() async {
    stopScanCalls += 1;
  }

  @override
  Future<void> connect(String deviceKey) async {
    connectedOrder.add(deviceKey);
    final gate = connectGates[deviceKey];
    if (gate != null) {
      await gate.future;
    }
    _connCtrls[deviceKey]?.add(true);
  }

  @override
  Future<void> disconnect(String deviceKey) async {
    _connCtrls[deviceKey]?.add(false);
  }

  @override
  Future<BleDiscoveredCharInfo> discoverOpenDisplayChar(String deviceKey) async =>
      const BleDiscoveredCharInfo(
        serviceUuid: '00002446-0000-1000-8000-00805f9b34fb',
        characteristicUuid: '00002446-0000-1000-8000-00805f9b34fb',
        write: true,
        writeWithoutResponse: true,
        notify: true,
      );

  @override
  Future<int?> requestMtu(String deviceKey, int mtu) async => 247;

  @override
  Future<void> requestConnectionPriority(
    String deviceKey,
    BleConnectionPriorityHint priority,
  ) async {}

  @override
  Future<void> subscribeNotifications(
    String deviceKey,
    String serviceUuid,
    String charUuid,
  ) async {}

  @override
  Future<void> unsubscribe(
    String deviceKey,
    String serviceUuid,
    String charUuid,
  ) async {}

  @override
  Future<void> write(
    String deviceKey,
    String serviceUuid,
    String charUuid,
    Uint8List data, {
    required bool withResponse,
  }) async {}

  Future<void> dispose() async {
    await _availCtrl.close();
    await _scanCtrl.close();
    for (final c in _connCtrls.values) {
      await c.close();
    }
    for (final c in _notifyCtrls.values) {
      await c.close();
    }
  }
}

void main() {
  TestWidgetsFlutterBinding.ensureInitialized();

  test(
    'OD-161 item 8: BleDiscoveryScanner cannot mutate membership, selection, or leases',
    () {
      final stripped = File('lib/src/ble/ble_discovery_scanner.dart')
          .readAsStringSync()
          .replaceAll(RegExp(r'/\*[\s\S]*?\*/'), '')
          .replaceAll(RegExp(r'//.*'), '');
      for (final forbidden in const [
        '_selectedTargetId',
        'ClaimTargetCommand',
        'IgnoreTargetCommand',
        'ForgetTargetCommand',
        'transportReleaseTargetLease',
        'TransportRunner',
      ]) {
        expect(
          RegExp('\\b$forbidden\\b').hasMatch(stripped),
          isFalse,
          reason: 'ble_discovery_scanner.dart must not reference $forbidden',
        );
      }
    },
  );

  test(
    'OD-161 item 8: rapid selection changes, ignored-tag rediscovery, and late probe after reselect',
    () async {
      final driver = _ScannerTestDriver();
      final store = SessionOnlyDeviceStore();
      final controller = BleBridgeController(
        driver: driver,
        simulated: true,
        externalLibrary: _locateBridgeLib(),
        registryStore: store,
        ownerFencingChannel: const UnsupportedPlatformTransportOwnerFencing(),
      );

      final gateA = Completer<void>();
      driver.connectGates['AA:BB:CC:DD:EE:A1'] = gateA;

      final tagA = frb_ble.DiscoveredDisplay(
        deviceKey: 'AA:BB:CC:DD:EE:A1',
        scanGeneration: BigInt.from(1),
        localName: 'Tag A',
        rssi: -50,
        hasMsd: true,
      );
      final tagB = frb_ble.DiscoveredDisplay(
        deviceKey: 'AA:BB:CC:DD:EE:B2',
        scanGeneration: BigInt.from(1),
        localName: 'Tag B',
        rssi: -55,
        hasMsd: true,
      );
      final tagC = frb_ble.DiscoveredDisplay(
        deviceKey: 'AA:BB:CC:DD:EE:C3',
        scanGeneration: BigInt.from(1),
        localName: 'Tag C',
        rssi: -60,
        hasMsd: true,
      );

      // 1. Rapid selection changes: A -> B -> C settles on C.
      controller.selectTag(tagA, autoProbe: false);
      controller.selectTag(tagB, autoProbe: false);
      controller.selectTag(tagC, autoProbe: false);
      expect(controller.selectedTargetId, tagC.deviceKey);

      // 2. Ignored-tag rediscovery: ignore A, rediscover A in a new scan ->
      //    A stays in ignoredTags and never re-enters visibleTags.
      expect(
        (await controller.ignoreTagAsync(tagA.deviceKey)).committed,
        isTrue,
      );
      await controller.startScan(requestPermissions: false);
      driver.emitAdv(tagA.deviceKey, name: 'Tag A Rediscovered', rssi: -40);
      await Future<void>.delayed(const Duration(milliseconds: 20));
      expect(
        controller.visibleTags.map((t) => t.deviceKey),
        isNot(contains(tagA.deviceKey)),
      );
      expect(
        controller.ignoredTags.map((t) => t.deviceKey),
        contains(tagA.deviceKey),
      );

      // 3. Late probe completing after selection changes: start probe on B,
      //    switch selection to C while B is in flight, then let B finish.
      final gateB = Completer<void>();
      driver.connectGates[tagB.deviceKey] = gateB;
      await controller.claimTagAsync(tagB.deviceKey);
      controller.selectTag(tagB, autoProbe: false);
      final probeFuture = controller.probeTagByKey(tagB.deviceKey, force: true);
      await Future<void>.delayed(const Duration(milliseconds: 10));
      controller.selectTag(tagC, autoProbe: false);
      expect(controller.selectedTargetId, tagC.deviceKey);

      gateB.completeError(StateError('late_probe_error'));
      await probeFuture;
      expect(
        controller.selectedTargetId,
        tagC.deviceKey,
        reason: 'late probe completion must not steal selection back to B',
      );
      expect(
        controller.lastError,
        isNull,
        reason: 'late probe error for B must not pollute selected tag C',
      );
      expect(controller.selectedTagConfig, isNull);

      gateA.complete();
      await controller.close();
      await driver.dispose();
    },
  );
}
