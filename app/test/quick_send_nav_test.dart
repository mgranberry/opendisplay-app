// ignore_for_file: deprecated_member_use
import 'dart:async';
import 'dart:typed_data';

import 'package:flutter_test/flutter_test.dart';
import 'package:opendisplay_studio/src/android/quick_send_bridge.dart';
import 'package:opendisplay_studio/src/android/quick_send_coordinator.dart';
import 'package:opendisplay_studio/src/ble/universal_ble_adapter.dart';
import 'package:opendisplay_studio/src/intake/image_intake.dart';
import 'package:opendisplay_studio/src/rust/ble.dart' as frb_ble;

class _FakeQuickSendDriver implements QuickSendDriver {
  final _ctrl = StreamController<void>.broadcast();
  final List<({String? targetName, String state})> tileUpdates = [];

  @override
  Future<bool> consumePendingQuickSend() async => false;

  @override
  Stream<void> get quickSendEvents => _ctrl.stream;

  @override
  Future<void> updateTileState({
    required String? targetName,
    required String state,
  }) async {
    tileUpdates.add((targetName: targetName, state: state));
  }

  Future<void> dispose() => _ctrl.close();
}

class _FakeBleDriver implements BlePlatformDriver {
  @override
  Stream<BleAdapterStatus> get availabilityStream => const Stream.empty();
  @override
  Stream<BlePlatformAdv> get scanStream => const Stream.empty();
  @override
  Stream<bool> connectionStream(String deviceKey) => const Stream.empty();
  @override
  Stream<Uint8List> notificationStream(String deviceKey, String charUuid) =>
      const Stream.empty();
  @override
  Future<BleAdapterStatus> ensureReady({bool requestPermissions = true}) async =>
      BleAdapterStatus.ready;
  @override
  Future<void> startScan() async {}
  @override
  Future<void> stopScan() async {}
  @override
  Future<void> connect(String deviceKey) async {}
  @override
  Future<void> disconnect(String deviceKey) async {}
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
}

class _StubBleController extends BleBridgeController {
  _StubBleController() : super(driver: _FakeBleDriver(), simulated: true);

  frb_ble.DiscoveredDisplay? fakeSelected;
  bool fakeUploading = false;
  bool fakeUncertain = false;
  BleAdapterStatus fakeStatus = BleAdapterStatus.ready;

  @override
  frb_ble.DiscoveredDisplay? get selectedTag => fakeSelected;

  @override
  bool isUploadingDevice(String deviceKey) =>
      fakeUploading && fakeSelected?.deviceKey == deviceKey;

  @override
  bool hasUncertainUpload(String deviceKey) =>
      fakeUncertain && fakeSelected?.deviceKey == deviceKey;

  @override
  BleAdapterStatus get status => fakeStatus;

  @override
  Future<void> loadRememberedDevices() async {}

  @override
  Future<void> discoverAndPrefetchConfigs({
    Duration scanDuration = const Duration(seconds: 15),
    bool requestPermissions = false,
  }) async {}
}

class _StubIntakeDriver implements ImageIntakeDriver {
  Completer<ImageIntakeBatch?>? pickCompleter;
  ImageIntakeBatch? nextBatch;
  final Uint8List itemBytes = Uint8List.fromList([0x89, 0x50, 0x4E, 0x47]);

  @override
  Future<void> clearTransientIntakeCache() async {}

  @override
  Future<ImageIntakeBatch?> getInitialSharedBatch() async => null;

  @override
  Stream<ImageIntakeBatch> get incomingShareStream => const Stream.empty();

  @override
  Future<ImageIntakeBatch?> pickVisualMedia({
    required bool allowMultiple,
    int maxItems = 10,
    ImageRetentionMode retention = ImageRetentionMode.transient,
  }) async {
    if (pickCompleter != null) {
      return pickCompleter!.future;
    }
    return nextBatch;
  }

  @override
  Future<Uint8List> readItemBytes(IntakeItem item) async => itemBytes;
}

frb_ble.DiscoveredDisplay _tag(String key, String name) {
  return frb_ble.DiscoveredDisplay(
    deviceKey: key,
    scanGeneration: BigInt.one,
    localName: name,
    rssi: -55,
    hasMsd: true,
  );
}

ImageIntakeBatch _singleImageBatch(String id) {
  return ImageIntakeBatch(
    source: ImageIntakeSource.localPicker,
    retention: ImageRetentionMode.transient,
    items: [
      IntakeItem(
        id: id,
        orderIndex: 0,
        source: ImageIntakeSource.localPicker,
        retention: ImageRetentionMode.transient,
        mimeType: 'image/png',
        inlineBytes: Uint8List.fromList([0x89, 0x50, 0x4E, 0x47]),
      ),
    ],
  );
}

void main() {
  test(
    'QuickSendCoordinator navigates to Studio before sending on admit',
    () async {
      final driver = _FakeQuickSendDriver();
      final ble = _StubBleController()
        ..fakeSelected = _tag('AA:BB:CC:DD:EE:01', 'Desk Frame');
      final intakeDriver = _StubIntakeDriver()
        ..nextBatch = _singleImageBatch('photo_1');
      final intake = ImageIntakeController(driver: intakeDriver);

      final events = <String>[];
      final snacks = <String>[];
      final coord = QuickSendCoordinator(
        driver: driver,
        ble: ble,
        intake: intake,
        onShowSnack: snacks.add,
        onNavigateToStudio: () => events.add('navigate_studio'),
        onSendToSelectedTag: ({String trigger = 'foreground'}) async {
          events.add('send:$trigger');
          return true;
        },
      );
      addTearDown(() async {
        coord.dispose();
        intake.dispose();
        ble.dispose();
        await driver.dispose();
      });

      await coord.handleTrigger();

      expect(events, ['navigate_studio', 'send:quick_send']);
      expect(snacks, isEmpty);
    },
  );

  test(
    'QuickSendCoordinator does NOT navigate or send when picker is cancelled',
    () async {
      final driver = _FakeQuickSendDriver();
      final ble = _StubBleController()
        ..fakeSelected = _tag('AA:BB:CC:DD:EE:01', 'Desk Frame');
      final intakeDriver = _StubIntakeDriver()..nextBatch = null;
      final intake = ImageIntakeController(driver: intakeDriver);

      var navigated = 0;
      var sent = 0;
      final coord = QuickSendCoordinator(
        driver: driver,
        ble: ble,
        intake: intake,
        onShowSnack: (_) {},
        onNavigateToStudio: () => navigated += 1,
        onSendToSelectedTag: ({String trigger = 'foreground'}) async {
          sent += 1;
          return true;
        },
      );
      addTearDown(() async {
        coord.dispose();
        intake.dispose();
        ble.dispose();
        await driver.dispose();
      });

      await coord.handleTrigger();

      expect(navigated, 0);
      expect(sent, 0);
    },
  );

  test(
    'QuickSendCoordinator does NOT navigate or send when rejected as busy',
    () async {
      final driver = _FakeQuickSendDriver();
      final ble = _StubBleController()
        ..fakeSelected = _tag('AA:BB:CC:DD:EE:01', 'Desk Frame')
        ..fakeUploading = true;
      final intakeDriver = _StubIntakeDriver()
        ..nextBatch = _singleImageBatch('photo_2');
      final intake = ImageIntakeController(driver: intakeDriver);

      var navigated = 0;
      var sent = 0;
      final snacks = <String>[];
      final coord = QuickSendCoordinator(
        driver: driver,
        ble: ble,
        intake: intake,
        onShowSnack: snacks.add,
        onNavigateToStudio: () => navigated += 1,
        onSendToSelectedTag: ({String trigger = 'foreground'}) async {
          sent += 1;
          return true;
        },
      );
      addTearDown(() async {
        coord.dispose();
        intake.dispose();
        ble.dispose();
        await driver.dispose();
      });

      await coord.handleTrigger();

      expect(navigated, 0);
      expect(sent, 0);
      expect(snacks, ['Transfer already in progress']);
    },
  );

  test(
    'QuickSendCoordinator blocks re-entrant trigger while picker is open and rejects post-pick busy',
    () async {
      final driver = _FakeQuickSendDriver();
      final ble = _StubBleController()
        ..fakeSelected = _tag('AA:BB:CC:DD:EE:01', 'Desk Frame');
      final pickCompleter = Completer<ImageIntakeBatch?>();
      final intakeDriver = _StubIntakeDriver()..pickCompleter = pickCompleter;
      final intake = ImageIntakeController(driver: intakeDriver);

      var navigated = 0;
      var sent = 0;
      final snacks = <String>[];
      final coord = QuickSendCoordinator(
        driver: driver,
        ble: ble,
        intake: intake,
        onShowSnack: snacks.add,
        onNavigateToStudio: () => navigated += 1,
        onSendToSelectedTag: ({String trigger = 'foreground'}) async {
          sent += 1;
          return true;
        },
      );
      addTearDown(() async {
        coord.dispose();
        intake.dispose();
        ble.dispose();
        await driver.dispose();
      });

      final first = coord.handleTrigger();
      await Future<void>.delayed(Duration.zero);

      // Second trigger while picker is open -> rejected as busy, no navigation.
      await coord.handleTrigger();
      expect(navigated, 0);
      expect(sent, 0);
      expect(snacks, ['Transfer already in progress']);

      // Device starts uploading before user finishes picking -> post-pick reject.
      ble.fakeUploading = true;
      pickCompleter.complete(_singleImageBatch('photo_3'));
      await first;

      expect(navigated, 0);
      expect(sent, 0);
      expect(snacks.length, 2);
    },
  );
}
