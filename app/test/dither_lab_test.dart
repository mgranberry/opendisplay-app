// ignore_for_file: deprecated_member_use
import 'dart:async';
import 'dart:typed_data';
import 'dart:ui' as ui;

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:opendisplay_studio/main.dart';
import 'package:opendisplay_studio/src/ble/remembered_device_store.dart';
import 'package:opendisplay_studio/src/ble/universal_ble_adapter.dart';
import 'package:opendisplay_studio/src/intake/image_intake.dart';
import 'package:opendisplay_studio/src/lab/dither_lab_controller.dart';
import 'package:opendisplay_studio/src/lab/dither_lab_screen.dart';
import 'package:opendisplay_studio/src/rust/api.dart' as frb;
import 'package:opendisplay_studio/src/rust/ble.dart' as frb_ble;
import 'package:opendisplay_studio/src/rust/fleet.dart' as frb_fleet;
import 'package:opendisplay_studio/src/rust/lab.dart' as frb_lab;
import 'package:opendisplay_studio/src/rust/lan.dart' as frb_lan;
import 'package:opendisplay_studio/src/shell/studio_capabilities.dart';
import 'package:opendisplay_studio/src/theme/studio_theme.dart';

import 'support/rust_mirror_store_test_helper.dart';

/// Valid 1×1 RGB PNG (69 bytes) decoded by Rust `od-photo`.
final Uint8List _kValidTinyPng = Uint8List.fromList(const [
  0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A,
  0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
  0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01,
  0x08, 0x02, 0x00, 0x00, 0x00, 0x90, 0x77, 0x53,
  0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41,
  0x54, 0x08, 0xD7, 0x63, 0xF8, 0xCF, 0xC0, 0x00,
  0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xDD, 0x8D,
  0xB0, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E,
  0x44, 0xAE, 0x42, 0x60, 0x82,
]);

void _testRgbaDecoder(
  Uint8List pixels,
  int width,
  int height,
  void Function(ui.Image image) onDecoded,
) {
  final recorder = ui.PictureRecorder();
  final canvas = ui.Canvas(recorder);
  canvas.drawRect(
    const ui.Rect.fromLTWH(0, 0, 4, 4),
    ui.Paint()..color = const ui.Color(0xFF9E5834),
  );
  final picture = recorder.endRecording();
  final img = picture.toImageSync(4, 4);
  picture.dispose();
  onDecoded(img);
}

Future<void> _waitForCondition(
  WidgetTester tester,
  bool Function() predicate, {
  Duration timeout = const Duration(seconds: 5),
}) async {
  final deadline = DateTime.now().add(timeout);
  while (!predicate()) {
    if (DateTime.now().isAfter(deadline)) {
      fail('Timed out waiting for condition');
    }
    await tester.runAsync(() => Future<void>.delayed(const Duration(milliseconds: 20)));
    await tester.pump();
  }
  await tester.pump();
}

class _NoopBleDriver implements BlePlatformDriver {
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

  void dispose() {
    _availCtrl.close();
    _scanCtrl.close();
  }
}

class _CapturingLanAdapter implements LanTransportAdapter {
  final List<frb_lan.LanUploadRequest> capturedUploads = [];

  @override
  Stream<frb_ble.TransferProgressEvent> openProgressStream(BigInt jobId) =>
      const Stream.empty();

  @override
  Future<frb_ble.ProbedDisplayConfig> probeTag({
    required BigInt jobId,
    required String host,
    required int port,
    required String deviceKey,
  }) async {
    return frb_ble.ProbedDisplayConfig(
      deviceKey: deviceKey,
      configReadOk: true,
      friendlyName: 'Living Room Frame',
      panelWidth: 32,
      panelHeight: 24,
      colorSchemeWire: 4,
      hasCalibration: false,
      driveModes: const [],
      activeWidthMm: 160,
      activeHeightMm: 96,
      screenDiagonalTenthsInch: 73,
      displayCount: 1,
      capacityEstimatorWire: 0,
    );
  }

  @override
  Future<frb_ble.TransferSessionReport> runUploadSession({
    required frb_lan.LanUploadRequest req,
  }) async {
    capturedUploads.add(req);
    return frb_ble.TransferSessionReport(
      jobId: req.jobId,
      connectionId: BigInt.one,
      deviceKey: req.deviceKey,
      simulated: false,
      attMtu: null,
      maxWriteValue: 0,
      maxWriteNrValue: 0,
      configReadOk: true,
      panelWidth: req.width,
      panelHeight: req.height,
      colorSchemeWire: req.colorSchemeWire,
      compressedUpload: true,
      outcome: 'completed',
      writes: BigInt.from(4),
      retransmissions: BigInt.zero,
      rawBytes: BigInt.from(128),
      encodedBytes: BigInt.from(64),
      transferUs: BigInt.from(1000),
      refreshUs: BigInt.from(2000),
      e2EUs: BigInt.from(3000),
      error: null,
    );
  }

  @override
  Future<frb_fleet.FleetClaimActionResult> claimDeviceSec2({
    required BigInt jobId,
    required String host,
    required int port,
    required String deviceKey,
    String? displayName,
    String? firmwareVersion,
    required String routeKind,
    BigInt? sessionTtlMs,
    required BigInt nowMs,
  }) async {
    throw UnimplementedError();
  }
}

Future<BleBridgeController> _makeBleController(
  WidgetTester tester, {
  required _NoopBleDriver driver,
  required _CapturingLanAdapter lanAdapter,
  bool seedLanPanel = false,
}) async {
  final ble = BleBridgeController(
    driver: driver,
    registryStore: SessionOnlyDeviceStore(),
    lanAdapter: lanAdapter,
    ownerFencingChannel: const UnsupportedPlatformTransportOwnerFencing(),
    externalLibrary: locateTestBridgeLib(),
  );
  if (seedLanPanel) {
    await tester.runAsync(() async {
      await ble.addLanEndpointAsync(
        host: '192.168.88.50',
        port: 8446,
        name: 'Living Room Frame',
      );
    });
    await _waitForCondition(
      tester,
      () =>
          !ble.isProbing &&
          ble.cachedConfigFor('lan:192.168.88.50:8446') != null,
    );
  }
  return ble;
}

void main() {
  setUpAll(() async {
    await ensureTestRustLib();
  });

  testWidgets('main.dart reaches DitherLabScreen and lists all 7 Rust methods', (
    tester,
  ) async {
    await tester.binding.setSurfaceSize(const Size(1000, 1400));
    addTearDown(() => tester.binding.setSurfaceSize(null));

    final driver = _NoopBleDriver();
    final lanAdapter = _CapturingLanAdapter();
    final ble = await _makeBleController(
      tester,
      driver: driver,
      lanAdapter: lanAdapter,
    );
    final intake = ImageIntakeController(driver: const NoopImageIntakeDriver());
    addTearDown(() async {
      await tester.runAsync(() async {
        await ble.close();
        ble.dispose();
        intake.dispose();
        driver.dispose();
      });
    });

    await tester.pumpWidget(
      OpenDisplayStudioApp(
        capabilities: const StudioCapabilities.portable(),
        bleController: ble,
        intakeController: intake,
        autoDiscoverOnBoot: false,
      ),
    );
    await tester.pumpAndSettle();

    final openLabButton = find.byKey(const ValueKey('open_dither_lab_button'));
    expect(openLabButton, findsOneWidget);
    await tester.tap(openLabButton);
    await tester.pumpAndSettle();

    expect(find.byType(DitherLabScreen), findsOneWidget);
    expect(find.byKey(const ValueKey('dither_lab_screen')), findsOneWidget);

    final rustMethods = frb.ditherLabListMethods();
    expect(rustMethods.length, 7);
    expect(rustMethods.any((m) => m.id == 'superdither_v1'), isTrue);
    expect(rustMethods.any((m) => m.id == 'superdither_final'), isTrue);
    await _waitForCondition(
      tester,
      () => find
          .byKey(ValueKey('dither_lab_method_${rustMethods.first.id}'))
          .evaluate()
          .isNotEmpty,
    );
    for (final m in rustMethods) {
      expect(
        find.byKey(ValueKey('dither_lab_method_${m.id}')),
        findsOneWidget,
      );
    }
  });

  testWidgets(
    'switching methods and tweaking sliders reuses sourceHandle and shows elapsedMs',
    (tester) async {
      await tester.binding.setSurfaceSize(const Size(1000, 1400));
      addTearDown(() => tester.binding.setSurfaceSize(null));

      final driver = _NoopBleDriver();
      final lanAdapter = _CapturingLanAdapter();
      final ble = await _makeBleController(
        tester,
        driver: driver,
        lanAdapter: lanAdapter,
        seedLanPanel: true,
      );

      final recordedRequests = <frb_lab.DitherLabRenderRequest>[];
      final controller = DitherLabController(
        ble: ble,
        debounce: Duration.zero,
        imageDecoder: _testRgbaDecoder,
        renderLab: (req) async {
          recordedRequests.add(req);
          return frb.ditherLabRender(req: req);
        },
      );
      addTearDown(() async {
        controller.dispose();
        await tester.runAsync(() async {
          await ble.close();
          ble.dispose();
          driver.dispose();
        });
      });

      await tester.pumpWidget(
        MaterialApp(
          theme: buildStudioTheme(),
          home: Scaffold(
            body: DitherLabScreen(ble: ble, controller: controller),
          ),
        ),
      );
      await _waitForCondition(tester, () => controller.methods.length == 7);

      // Load photo -> first render sends encoded bytes and caches Rust sourceHandle.
      await tester.runAsync(() => controller.setEncodedPhoto(_kValidTinyPng));
      await tester.pump();

      expect(recordedRequests.length, 1);
      expect(recordedRequests.first.encodedBytes, isNotEmpty);
      expect(recordedRequests.first.sourceHandle, isNull);
      final cachedHandle = controller.sourceHandle;
      expect(cachedHandle, isNotNull);

      expect(
        find.byKey(const ValueKey('dither_lab_elapsed_badge')),
        findsOneWidget,
      );
      expect(
        find.byKey(const ValueKey('dither_lab_palette_badge')),
        findsOneWidget,
      );
      expect(
        find.byKey(const ValueKey('dither_lab_measured_badge')),
        findsOneWidget,
      );

      // Switch method via UI chip -> must reuse cached sourceHandle with empty encodedBytes.
      final secondMethod = controller.methods[1];
      final chipFinder = find.byKey(
        ValueKey('dither_lab_method_${secondMethod.id}'),
      );
      await tester.ensureVisible(chipFinder);
      await tester.tap(chipFinder);
      await _waitForCondition(
        tester,
        () => recordedRequests.length == 2 && !controller.isRendering,
      );

      expect(recordedRequests.last.methodId, secondMethod.id);
      expect(recordedRequests.last.sourceHandle, cachedHandle);
      expect(recordedRequests.last.encodedBytes, isEmpty);

      // Tweak Gamma, Vibrance, Sharpen, Gallery Matte -> all reuse sourceHandle.
      await tester.runAsync(
        () => controller.updateParams(
          const frb_lab.DitherLabParams(
            gamma: 1.3,
            vibrance: 1.4,
            sharpen: 0.6,
            contrast: 1.15,
            autoContrast: true,
            edgeWeight: 0.8,
            dbsPasses: 3,
            mattePx: 12,
          ),
          immediate: true,
        ),
      );
      await tester.pump();

      expect(recordedRequests.length, 3);
      expect(recordedRequests.last.sourceHandle, cachedHandle);
      expect(recordedRequests.last.encodedBytes, isEmpty);
      expect(recordedRequests.last.params.gamma, closeTo(1.3, 1e-6));
      expect(recordedRequests.last.params.vibrance, closeTo(1.4, 1e-6));
      expect(recordedRequests.last.params.sharpen, closeTo(0.6, 1e-6));
      expect(recordedRequests.last.params.mattePx, 12);
    },
  );

  testWidgets(
    'Send to Panel passes exact selected labMethod and labParams to real upload path',
    (tester) async {
      await tester.binding.setSurfaceSize(const Size(1000, 1400));
      addTearDown(() => tester.binding.setSurfaceSize(null));

      final driver = _NoopBleDriver();
      final lanAdapter = _CapturingLanAdapter();
      final ble = await _makeBleController(
        tester,
        driver: driver,
        lanAdapter: lanAdapter,
        seedLanPanel: true,
      );

      final controller = DitherLabController(
        ble: ble,
        debounce: Duration.zero,
        imageDecoder: _testRgbaDecoder,
      );
      addTearDown(() async {
        controller.dispose();
        await tester.runAsync(() async {
          await ble.close();
          ble.dispose();
          driver.dispose();
        });
      });

      await tester.pumpWidget(
        MaterialApp(
          theme: buildStudioTheme(),
          home: Scaffold(
            body: DitherLabScreen(ble: ble, controller: controller),
          ),
        ),
      );
      await _waitForCondition(tester, () => controller.methods.length == 7);

      await tester.runAsync(() => controller.setEncodedPhoto(_kValidTinyPng));
      await tester.runAsync(() => controller.selectMethod('fast_edge_dbs'));
      const customParams = frb_lab.DitherLabParams(
        gamma: 1.25,
        vibrance: 1.35,
        sharpen: 0.5,
        contrast: 1.1,
        autoContrast: true,
        edgeWeight: 0.9,
        dbsPasses: 3,
        mattePx: 8,
      );
      await tester.runAsync(
        () => controller.updateParams(customParams, immediate: true),
      );
      await tester.pump();

      final sendButton = find.byKey(const ValueKey('dither_lab_send_button'));
      await tester.tap(sendButton);
      await _waitForCondition(
        tester,
        () => lanAdapter.capturedUploads.length == 1 && !controller.isSending,
      );

      final req = lanAdapter.capturedUploads.single;
      expect(req.host, '192.168.88.50');
      expect(req.labMethod, 'fast_edge_dbs');
      expect(req.labParams, customParams);
      expect(req.encodedImage, _kValidTinyPng);

      expect(
        find.byKey(const ValueKey('dither_lab_status_banner')),
        findsOneWidget,
      );
    },
  );

  testWidgets('Send to Panel fails closed with error banner when offline', (
    tester,
  ) async {
    await tester.binding.setSurfaceSize(const Size(1000, 1400));
    addTearDown(() => tester.binding.setSurfaceSize(null));

    final driver = _NoopBleDriver();
    final lanAdapter = _CapturingLanAdapter();
    final ble = await _makeBleController(
      tester,
      driver: driver,
      lanAdapter: lanAdapter,
      seedLanPanel: false,
    );

    final controller = DitherLabController(
      ble: ble,
      debounce: Duration.zero,
      imageDecoder: _testRgbaDecoder,
    );
    addTearDown(() async {
      controller.dispose();
      await tester.runAsync(() async {
        await ble.close();
        ble.dispose();
        driver.dispose();
      });
    });

    await tester.pumpWidget(
      MaterialApp(
        theme: buildStudioTheme(),
        home: Scaffold(
          body: DitherLabScreen(ble: ble, controller: controller),
        ),
      ),
    );
    await _waitForCondition(tester, () => controller.methods.length == 7);
    await tester.runAsync(() => controller.setEncodedPhoto(_kValidTinyPng));
    await tester.pump();

    await tester.tap(find.byKey(const ValueKey('dither_lab_send_button')));
    await tester.pump();

    expect(lanAdapter.capturedUploads, isEmpty);
    expect(
      find.byKey(const ValueKey('dither_lab_error_banner')),
      findsOneWidget,
    );
  });
}
