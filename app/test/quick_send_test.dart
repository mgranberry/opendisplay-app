// ignore_for_file: deprecated_member_use
import 'dart:async';
import 'dart:io';

import 'package:flutter/material.dart';
import 'package:flutter_rust_bridge/flutter_rust_bridge_for_generated.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:opendisplay_studio/main.dart';
import 'package:opendisplay_studio/src/android/quick_send_bridge.dart';
import 'package:opendisplay_studio/src/ble/remembered_device_store.dart';
import 'package:opendisplay_studio/src/ble/universal_ble_adapter.dart';
import 'package:opendisplay_studio/src/bridge/studio_bridge.dart';
import 'package:opendisplay_studio/src/intake/image_intake.dart';
import 'package:opendisplay_studio/src/mock/studio_mocks.dart';
import 'package:opendisplay_studio/src/rust/api.dart' as frb;
import 'package:opendisplay_studio/src/rust/ble.dart' as frb_ble;
import 'package:opendisplay_studio/src/rust/lab.dart' as frb_lab;
import 'package:opendisplay_studio/src/widgets/display_studio_card.dart';

String? _locateDebugBridgeLib() {
  for (final path in [
    '../target/debug/libod_bridge.so',
    'target/debug/libod_bridge.so',
  ]) {
    if (File(path).existsSync()) return File(path).absolute.path;
  }
  return null;
}

class _OfflineBridge implements StudioBridge {
  @override
  Future<void> ensureInitialized() async {}

  @override
  List<frb.BridgeDeviceInfo> listScriptedDevices() => const [];

  @override
  BigInt allocateJobId() => BigInt.one;

  @override
  bool cancelUpload(BigInt jobId) => true;

  @override
  Future<frb.PreviewResponse> renderPreviewRgba(frb.PreviewRequest req) async =>
      frb.PreviewResponse(
        generation: req.generation,
        width: req.width,
        height: req.height,
        colorSchemeWire: req.colorSchemeWire,
        paletteId: 'ideal_mono',
        previewRgba: Uint8List(req.width * req.height * 4),
        canonicalPixels: Uint8List(req.width * req.height),
        fingerprintHex: '0' * 64,
      );

  @override
  Stream<frb.UploadProgressEvent> runScriptedUpload(
    frb.ScriptedUploadRequest req,
  ) => const Stream.empty();

  @override
  Future<frb.UploadSummary> runScriptedUploadOnce(
    frb.ScriptedUploadRequest req,
  ) async => frb.UploadSummary(
    jobId: req.jobId,
    deviceId: req.deviceId,
    outcome: 'completed',
    writes: BigInt.zero,
    retransmissions: BigInt.zero,
    rawBytes: BigInt.zero,
    encodedBytes: BigInt.zero,
    transferUs: BigInt.zero,
    refreshUs: BigInt.zero,
    e2EUs: BigInt.zero,
  );
}

class _FakeQuickSendDriver implements QuickSendDriver {
  bool pending = false;
  final _ctrl = StreamController<void>.broadcast();
  final List<({String? targetName, String state})> tileUpdates = [];

  void trigger() => _ctrl.add(null);

  @override
  Future<bool> consumePendingQuickSend() async {
    final p = pending;
    pending = false;
    return p;
  }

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
  BleAdapterStatus nextStatus = BleAdapterStatus.ready;
  int stopScanCalls = 0;
  final _availCtrl = StreamController<BleAdapterStatus>.broadcast();
  final _scanCtrl = StreamController<BlePlatformAdv>.broadcast();

  @override
  Stream<BleAdapterStatus> get availabilityStream => _availCtrl.stream;

  @override
  Stream<BlePlatformAdv> get scanStream => _scanCtrl.stream;

  @override
  Stream<bool> connectionStream(String deviceKey) => const Stream.empty();

  @override
  Stream<Uint8List> notificationStream(String deviceKey, String charUuid) =>
      const Stream.empty();

  @override
  Future<BleAdapterStatus> ensureReady({bool requestPermissions = true}) async =>
      nextStatus;

  @override
  Future<void> startScan() async {}

  @override
  Future<void> stopScan() async {
    stopScanCalls += 1;
  }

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

  Future<void> dispose() async {
    await _availCtrl.close();
    await _scanCtrl.close();
  }
}

class _FakeBleController extends BleBridgeController {
  _FakeBleController({
    required super.driver,
  }) : super(simulated: true);

  bool _fakeUploading = false;
  bool _fakeScanning = false;
  BleAdapterStatus _fakeStatus = BleAdapterStatus.ready;
  frb_ble.DiscoveredDisplay? _fakeSelected;
  int admittedUploads = 0;

  void setFakeState({
    bool? uploading,
    bool? scanning,
    BleAdapterStatus? status,
    frb_ble.DiscoveredDisplay? selected,
  }) {
    if (uploading != null) _fakeUploading = uploading;
    if (scanning != null) _fakeScanning = scanning;
    if (status != null) _fakeStatus = status;
    _fakeSelected = selected;
    notifyListeners();
  }

  @override
  bool get isUploading => _fakeUploading;

  @override
  bool isUploadingDevice(String deviceKey) =>
      _fakeUploading && _fakeSelected?.deviceKey == deviceKey;

  @override
  bool get isScanning => _fakeScanning;

  @override
  BleAdapterStatus get status => _fakeStatus;

  @override
  frb_ble.DiscoveredDisplay? get selectedTag => _fakeSelected;

  @override
  List<frb_ble.DiscoveredDisplay> get visibleTags =>
      _fakeSelected == null ? const [] : [_fakeSelected!];

  @override
  Future<void> loadRememberedDevices() async {}

  @override
  Future<void> discoverAndPrefetchConfigs({
    Duration scanDuration = const Duration(seconds: 15),
    bool requestPermissions = false,
  }) async {}

  @override
  Future<void> stopScan() async {
    _fakeScanning = false;
    notifyListeners();
  }

  @override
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
    String? labMethod,
    frb_lab.DitherLabParams? labParams,
  }) async {
    admittedUploads += 1;
    return null;
  }
}

class _FakeIntakeDriver implements ImageIntakeDriver {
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
  }) async => null;

  @override
  Future<Uint8List> readItemBytes(IntakeItem item) async => Uint8List(0);
}

void main() {
  testWidgets(
    'OD-43 Quick-Send reports absent device, denied permission, blocks double-admission, and stops scan on pause',
    (tester) async {
      final bleDriver = _FakeBleDriver();
      final ble = _FakeBleController(driver: bleDriver);
      final quickSend = _FakeQuickSendDriver();
      final intake = ImageIntakeController(driver: _FakeIntakeDriver());
      final mocks = StudioMockStore();

      await tester.pumpWidget(
        OpenDisplayStudioApp(
          bridge: _OfflineBridge(),
          bleController: ble,
          intakeController: intake,
          mockStore: mocks,
          autoDiscoverOnBoot: false,
          quickSendDriver: quickSend,
        ),
      );
      await tester.pumpAndSettle();

      // 1) Absent device -> actionable message, 0 admitted jobs.
      quickSend.trigger();
      await tester.pumpAndSettle();
      expect(
        find.text('No display selected — scan or choose a display first'),
        findsOneWidget,
      );
      expect(ble.admittedUploads, 0);

      // 2) Denied permission -> actionable message + banner, 0 admitted jobs.
      ble.setFakeState(
        status: BleAdapterStatus.permissionDenied,
        selected: frb_ble.DiscoveredDisplay(
          deviceKey: 'AA:BB:CC:DD:EE:01',
          scanGeneration: BigInt.one,
          localName: 'Kitchen Display',
          rssi: -60,
          hasMsd: true,
        ),
      );
      await tester.pumpAndSettle();
      expect(find.text('Bluetooth permission needed'), findsOneWidget);
      quickSend.trigger();
      await tester.pumpAndSettle();
      expect(
        find.text('Bluetooth permission required for Quick Send'),
        findsOneWidget,
      );
      expect(ble.admittedUploads, 0);

      // 3) Repeated activation while uploading -> single admitted job, no replay.
      ble.setFakeState(
        uploading: true,
        status: BleAdapterStatus.ready,
        selected: ble.selectedTag,
      );
      quickSend.trigger();
      await tester.pumpAndSettle();
      expect(find.text('Transfer already in progress'), findsOneWidget);
      expect(ble.admittedUploads, 0);

      // 4) Background/pause stops active BLE scan cleanly.
      ble.setFakeState(uploading: false, scanning: true, selected: ble.selectedTag);
      tester.binding.handleAppLifecycleStateChanged(AppLifecycleState.paused);
      await tester.pumpAndSettle();
      expect(ble.isScanning, isFalse);

      await tester.pumpWidget(const SizedBox.shrink());
      await tester.pump();
      await quickSend.dispose();
      await bleDriver.dispose();
    },
  );

  final libPath = _locateDebugBridgeLib();
  test(
    'OD-43 enforces Android 5-in-30s scan throttle and recovers after 30s',
    () async {
      var now = DateTime(2026, 12, 14, 12, 0, 0);
      final driver = _FakeBleDriver();
      final controller = BleBridgeController(
        driver: driver,
        simulated: true,
        externalLibrary: ExternalLibrary.open(libPath!),
        store: MemoryRememberedDeviceStore(),
        ownerFencingChannel: const UnsupportedPlatformTransportOwnerFencing(),
        clock: () => now,
      );

      for (var i = 0; i < BleBridgeController.maxScansPer30s; i++) {
        now = now.add(const Duration(seconds: 1));
        expect(await controller.startScan(), BleAdapterStatus.scanning);
      }

      // 6th scan within 30s is throttled cleanly without calling driver.
      now = now.add(const Duration(seconds: 1));
      await controller.startScan();
      expect(controller.lastError, contains('Android OS discovery limits'));

      // After 30s window elapses, scanning resumes.
      now = now.add(const Duration(seconds: 31));
      expect(await controller.startScan(), BleAdapterStatus.scanning);

      controller.dispose();
      await driver.dispose();
    },
    skip: libPath == null
        ? 'Run `cargo build -p od-bridge` to enable live BLE bridge FFI test'
        : false,
  );

  test('LanEndpoint.tryParse enforces non-empty host and 1..65535 port', () {
    expect(LanEndpoint.tryParse('', 2446), isNull);
    expect(LanEndpoint.tryParse('   ', 2446), isNull);
    expect(LanEndpoint.tryParse('192.168.1.50', 0), isNull);
    expect(LanEndpoint.tryParse('192.168.1.50', 65536), isNull);
    final ok = LanEndpoint.tryParse(' 192.168.1.50 ', 2446);
    expect(ok, isNotNull);
    expect(ok!.host, '192.168.1.50');
    expect(ok.port, 2446);
  });

  test(
    'loadRememberedDevices is single-flight and retireAll(newStatus: null) preserves permissionDenied',
    () async {
      var loadCalls = 0;
      final delayedStore = _SlowMemoryStore(
        onLoad: () {
          loadCalls += 1;
        },
      );
      final driver = _FakeBleDriver()
        ..nextStatus = BleAdapterStatus.permissionDenied;
      final controller = BleBridgeController(
        driver: driver,
        simulated: true,
        externalLibrary: ExternalLibrary.open(libPath!),
        store: delayedStore,
        ownerFencingChannel: const UnsupportedPlatformTransportOwnerFencing(),
      );

      await Future.wait([
        controller.loadRememberedDevices(),
        controller.loadRememberedDevices(),
      ]);
      expect(loadCalls, 1);

      expect(await controller.startScan(), BleAdapterStatus.permissionDenied);
      await controller.retireAll('engine_detached', newStatus: null);
      expect(controller.status, BleAdapterStatus.permissionDenied);

      controller.dispose();
      await driver.dispose();
    },
    skip: libPath == null
        ? 'Run `cargo build -p od-bridge` to enable live BLE bridge FFI test'
        : false,
  );

  testWidgets(
    'DisplayStudioCard shows explicit uncertain report copy and Acknowledge button',
    (tester) async {
      var dismissed = false;
      final tag = frb_ble.DiscoveredDisplay(
        deviceKey: 'ble:AA:BB:CC:DD:EE:FF',
        scanGeneration: BigInt.one,
        localName: 'Studio Tag',
        rssi: -50,
        hasMsd: false,
      );
      final report = frb_ble.TransferSessionReport(
        jobId: BigInt.from(7),
        connectionId: BigInt.one,
        deviceKey: tag.deviceKey,
        simulated: true,
        maxWriteValue: 244,
        maxWriteNrValue: 244,
        configReadOk: true,
        panelWidth: 800,
        panelHeight: 480,
        colorSchemeWire: 0,
        compressedUpload: false,
        outcome: 'uncertain',
        writes: BigInt.zero,
        retransmissions: BigInt.zero,
        rawBytes: BigInt.zero,
        encodedBytes: BigInt.zero,
        transferUs: BigInt.zero,
        refreshUs: BigInt.zero,
        e2EUs: BigInt.zero,
      );

      await tester.pumpWidget(
        MaterialApp(
          home: Scaffold(
            body: SingleChildScrollView(
              child: DisplayStudioCard(
                tag: tag,
                isSelected: true,
                isClaimed: true,
                isProbing: false,
                isUploadingThis: false,
                anyUploading: false,
                hasPrimedPhoto: false,
                previewLoading: false,
                photoCount: 0,
                selectedPhotoIndex: 0,
                rotationDeg: 0,
                fitMode: 'cover',
                autoContrast: false,
                algorithm: 'burkes',
                activeColorSchemeWire: 0,
                report: report,
                onSelect: () {},
                onClaim: () {},
                onIgnore: () {},
                onPickPhoto: () {},
                onRotate: () {},
                onToggleFitMode: () {},
                onToggleAutoContrast: (_) {},
                onAlgorithmChanged: (_) {},
                onDriveModeChanged: (_) {},
                onPrevPhoto: () {},
                onNextPhoto: () {},
                onSend: () {},
                onCancelUpload: () {},
                onDismissReport: () => dismissed = true,
              ),
            ),
          ),
        ),
      );

      expect(
        find.text('Display state uncertain — verify screen before resending'),
        findsOneWidget,
      );
      expect(find.text('Acknowledge'), findsOneWidget);
      await tester.tap(find.text('Acknowledge'));
      await tester.pump();
      expect(dismissed, isTrue);
    },
  );
}

class _SlowMemoryStore implements RememberedDeviceStore {
  _SlowMemoryStore({required this.onLoad});

  final VoidCallback onLoad;

  @override
  Future<String?> loadJson() async {
    onLoad();
    await Future<void>.delayed(const Duration(milliseconds: 20));
    return null;
  }

  @override
  Future<void> saveJson(String json) async {}
}
