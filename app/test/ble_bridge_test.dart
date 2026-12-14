import 'dart:async';
import 'dart:io';

import 'package:flutter_rust_bridge/flutter_rust_bridge_for_generated.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:opendisplay_studio/src/ble/universal_ble_adapter.dart';
import 'package:opendisplay_studio/src/rust/api.dart' as frb;
import 'package:opendisplay_studio/src/rust/ble.dart' as frb_ble;

String? _locateDebugBridgeLib() {
  final candidates = [
    '../target/debug/libod_bridge.so',
    'target/debug/libod_bridge.so',
    '../target/debug/libod_bridge.dylib',
    '../target/debug/od_bridge.dll',
  ];
  for (final path in candidates) {
    if (File(path).existsSync()) {
      return File(path).absolute.path;
    }
  }
  return null;
}

class _FakeBlePlatformDriver implements BlePlatformDriver {
  BleAdapterStatus nextStatus = BleAdapterStatus.ready;
  bool listenerInstalledBeforeSubscribe = false;
  bool hasNotificationListener = false;
  int connectCount = 0;
  int disconnectCount = 0;

  final _availCtrl = StreamController<BleAdapterStatus>.broadcast();
  final _scanCtrl = StreamController<BlePlatformAdv>.broadcast();
  final _connCtrls = <String, StreamController<bool>>{};
  final _notifyCtrls = <String, StreamController<Uint8List>>{};

  @override
  Stream<BleAdapterStatus> get availabilityStream => _availCtrl.stream;

  @override
  Stream<BlePlatformAdv> get scanStream => _scanCtrl.stream;

  @override
  Stream<bool> connectionStream(String deviceKey) =>
      _connCtrls.putIfAbsent(deviceKey, StreamController<bool>.broadcast).stream;

  @override
  Stream<Uint8List> notificationStream(String deviceKey, String charUuid) {
    hasNotificationListener = true;
    return _notifyCtrls
        .putIfAbsent(deviceKey, StreamController<Uint8List>.broadcast)
        .stream;
  }

  @override
  Future<BleAdapterStatus> ensureReady({bool requestPermissions = true}) async =>
      nextStatus;

  @override
  Future<void> startScan() async {}

  @override
  Future<void> stopScan() async {}

  @override
  Future<void> connect(String deviceKey) async {
    connectCount += 1;
    // Emit a stale/premature `false` before connect completes; must be ignored.
    _connCtrls[deviceKey]?.add(false);
    await Future<void>.delayed(const Duration(milliseconds: 5));
    _connCtrls[deviceKey]?.add(true);
  }

  @override
  Future<void> disconnect(String deviceKey) async {
    disconnectCount += 1;
    _connCtrls[deviceKey]?.add(false);
  }

  @override
  Future<BleDiscoveredCharInfo> discoverOpenDisplayChar(
    String deviceKey,
  ) async => const BleDiscoveredCharInfo(
    serviceUuid: '00002446-0000-1000-8000-00805f9b34fb',
    characteristicUuid: '00002446-0000-1000-8000-00805f9b34fb',
    write: true,
    writeWithoutResponse: true,
    notify: true,
  );

  @override
  Future<int?> requestMtu(String deviceKey, int mtu) async => 247;

  @override
  Future<void> subscribeNotifications(
    String deviceKey,
    String serviceUuid,
    String charUuid,
  ) async {
    listenerInstalledBeforeSubscribe = hasNotificationListener;
  }

  @override
  Future<void> unsubscribe(
    String deviceKey,
    String serviceUuid,
    String charUuid,
  ) async {
    hasNotificationListener = false;
  }

  @override
  Future<void> write(
    String deviceKey,
    String serviceUuid,
    String charUuid,
    Uint8List data, {
    required bool withResponse,
  }) async {
    // Emit a minimal READ_IDENT ACK notification synchronously before write returns.
    final op = data.length >= 2 ? data[1] : 0;
    if (op == 0x46) {
      _notifyCtrls[deviceKey]?.add(
        Uint8List.fromList([0x00, 0x46, 0, 0, 0, 0, 0, 0]),
      );
    }
  }

  void emitAdv(BlePlatformAdv adv) => _scanCtrl.add(adv);
  void emitAvailability(BleAdapterStatus s) => _availCtrl.add(s);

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
  final libPath = _locateDebugBridgeLib();

  test(
    'OD-104 BLE adapter normalizes MSD, handles permission/BT off, enforces listener-before-subscribe, and retires on shutdown',
    () async {
      final driver = _FakeBlePlatformDriver();
      final controller = BleBridgeController(
        driver: driver,
        simulated: true,
        externalLibrary: ExternalLibrary.open(libPath!),
      );

      // 1) Permission denied returns typed state cleanly.
      driver.nextStatus = BleAdapterStatus.permissionDenied;
      expect(await controller.startScan(), BleAdapterStatus.permissionDenied);

      // 2) Bluetooth powered off returns typed state cleanly.
      driver.nextStatus = BleAdapterStatus.poweredOff;
      expect(await controller.startScan(), BleAdapterStatus.poweredOff);

      // 3) Ready scan ingests missing-UUID 0x2446 MSD and deduplicates by deviceKey.
      driver.nextStatus = BleAdapterStatus.ready;
      expect(await controller.startScan(), BleAdapterStatus.scanning);

      driver.emitAdv(
        BlePlatformAdv(
          deviceKey: 'AA:BB:CC:DD:EE:01',
          localName: 'OpenDisplay-X4',
          serviceUuids16: const [],
          manufacturerEntries: [
            frb_ble.BleMsdEntry(
              companyId: 0x2446,
              payload: Uint8List.fromList([1, 2, 3, 4, 5, 6, 7]),
            ),
          ],
          rssi: -52,
        ),
      );
      driver.emitAdv(
        BlePlatformAdv(
          deviceKey: 'AA:BB:CC:DD:EE:01',
          localName: 'OpenDisplay-X4',
          serviceUuids16: const [0x2446],
          manufacturerEntries: const [],
          rssi: -45,
        ),
      );
      await Future<void>.delayed(Duration.zero);
      expect(controller.tags.length, 1);
      expect(controller.tags.first.rssi, -45);
      expect(controller.selectedTag?.deviceKey, 'AA:BB:CC:DD:EE:01');

      // 4) Stop scan drops subsequent late advertisements.
      await controller.stopScan();
      driver.emitAdv(
        const BlePlatformAdv(
          deviceKey: 'AA:BB:CC:DD:EE:02',
          localName: 'LateTag',
          serviceUuids16: [0x2446],
        ),
      );
      await Future<void>.delayed(Duration.zero);
      expect(controller.tags.length, 1);

      // 5) Adapter shutdown event retires scan & connections cleanly.
      driver.emitAvailability(BleAdapterStatus.poweredOff);
      await Future<void>.delayed(const Duration(milliseconds: 20));
      expect(controller.status, BleAdapterStatus.poweredOff);

      // 6) Listener-before-subscribe + stale callback rejection via live Rust FFI.
      expect(frb.bleOnNotification(
        connectionId: BigInt.from(9999),
        subscriptionId: BigInt.from(1),
        data: Uint8List.fromList([0x00, 0x46]),
      ), isFalse);

      controller.dispose();
      await driver.dispose();
    },
    skip: libPath == null
        ? 'Run `cargo build -p od-bridge` to enable live BLE bridge FFI test'
        : false,
  );

  test(
    'OD-104 ignores premature disconnect and blocks double-tap re-entry',
    () async {
      final driver = _FakeBlePlatformDriver();
      final controller = BleBridgeController(
        driver: driver,
        simulated: true,
        externalLibrary: ExternalLibrary.open(libPath!),
      );
      driver.nextStatus = BleAdapterStatus.ready;
      await controller.startScan();
      driver.emitAdv(
        const BlePlatformAdv(
          deviceKey: 'AA:BB:CC:DD:EE:09',
          localName: 'OpenDisplay-Race',
          serviceUuids16: [0x2446],
        ),
      );
      await Future<void>.delayed(Duration.zero);
      expect(controller.selectedTag?.deviceKey, 'AA:BB:CC:DD:EE:09');

      // Double-tap sendTestPattern synchronously: second call must return null immediately.
      final f1 = controller.sendTestPattern();
      final f2 = controller.sendTestPattern();
      expect(await f2, isNull);
      await Future<void>.delayed(const Duration(milliseconds: 40));
      // Premature false during connect() must NOT have aborted the connection.
      expect(driver.connectCount, 1);
      expect(driver.listenerInstalledBeforeSubscribe, isTrue);

      await controller.cancelUpload();
      await f1;
      controller.dispose();
      await driver.dispose();
    },
    skip: libPath == null
        ? 'Run `cargo build -p od-bridge` to enable live BLE bridge FFI test'
        : false,
  );
}
