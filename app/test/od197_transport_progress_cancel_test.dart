import 'dart:async';
import 'dart:io';

import 'package:flutter_rust_bridge/flutter_rust_bridge_for_generated.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:opendisplay_studio/src/ble/remembered_device_store.dart';
import 'package:opendisplay_studio/src/ble/universal_ble_adapter.dart';
import 'package:opendisplay_studio/src/editor/photo_editor_controller.dart';
import 'package:opendisplay_studio/src/intake/image_intake.dart';
import 'package:opendisplay_studio/src/rust/ble.dart' as frb_ble;
import 'package:opendisplay_studio/src/rust/fleet.dart' as frb_fleet;
import 'package:opendisplay_studio/src/rust/lan.dart' as frb_lan;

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

class _StageBleDriver implements BlePlatformDriver {
  final _availCtrl = StreamController<BleAdapterStatus>.broadcast();
  final _scanCtrl = StreamController<BlePlatformAdv>.broadcast();
  final _connCtrls = <String, StreamController<bool>>{};
  final _notifyCtrls = <String, StreamController<Uint8List>>{};

  Completer<void>? connectGate;
  Completer<void>? discoverGate;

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
  Future<void> stopScan() async {}

  @override
  Future<void> connect(String deviceKey) async {
    if (connectGate != null) {
      await connectGate!.future;
    }
    _connCtrls[deviceKey]?.add(true);
  }

  @override
  Future<void> disconnect(String deviceKey) async {
    _connCtrls[deviceKey]?.add(false);
  }

  @override
  Future<BleDiscoveredCharInfo> discoverOpenDisplayChar(
    String deviceKey,
  ) async {
    if (discoverGate != null) {
      await discoverGate!.future;
    }
    return const BleDiscoveredCharInfo(
      serviceUuid: '00002446-0000-1000-8000-00805f9b34fb',
      characteristicUuid: '00002446-0000-1000-8000-00805f9b34fb',
      write: true,
      writeWithoutResponse: true,
      notify: true,
    );
  }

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
  }) async {
    if (data.length < 2) return;
    final op = (data[0] << 8) | data[1];
    void notify(List<int> bytes) {
      Future<void>.microtask(
        () => _notifyCtrls[deviceKey]?.add(Uint8List.fromList(bytes)),
      );
    }

    switch (op) {
      case 0x0046:
        notify([0x00, 0x46, 0, 0, 0, 0, 0, 0]);
      case 0x0040:
        notify([0xFF, 0x40]);
      case 0x0080:
        notify([0x00, 0x80, 0x01, 0x08, 0x01, 0xF4, 0x00, 0x00]);
      case 0x0081:
        final seq = data.length > 2 ? data[2] : 0;
        notify([0x00, 0x81, seq, 0x01, 0x00, 0x00, 0x00]);
      case 0x0082:
        notify([0x00, 0x82]);
        Future<void>.delayed(
          const Duration(milliseconds: 2),
          () => _notifyCtrls[deviceKey]?.add(Uint8List.fromList([0x00, 0x73])),
        );
      case 0x0070:
        notify([0x00, 0x70]);
      case 0x0071:
        notify([0x00, 0x71]);
      case 0x0072:
        notify([0x00, 0x72]);
        Future<void>.delayed(
          const Duration(milliseconds: 2),
          () => _notifyCtrls[deviceKey]?.add(Uint8List.fromList([0x00, 0x73])),
        );
    }
  }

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

class _ControllableLanAdapter implements LanTransportAdapter {
  final progressCtrl =
      StreamController<frb_ble.TransferProgressEvent>.broadcast();
  Completer<frb_ble.TransferSessionReport>? uploadCompleter;
  Object? throwOnUpload;
  Uint8List? lastEncodedImage;

  @override
  Stream<frb_ble.TransferProgressEvent> openProgressStream(BigInt jobId) =>
      progressCtrl.stream;

  @override
  Future<frb_ble.TransferSessionReport> runUploadSession({
    required frb_lan.LanUploadRequest req,
  }) async {
    lastEncodedImage = req.encodedImage;
    if (uploadCompleter != null) {
      return uploadCompleter!.future;
    }
    if (throwOnUpload != null) {
      throw throwOnUpload!;
    }
    return frb_ble.TransferSessionReport(
      jobId: req.jobId,
      connectionId: BigInt.one,
      deviceKey: req.deviceKey,
      simulated: true,
      attMtu: null,
      maxWriteValue: 1400,
      maxWriteNrValue: 1400,
      configReadOk: true,
      panelWidth: 800,
      panelHeight: 480,
      colorSchemeWire: 4,
      compressedUpload: true,
      outcome: 'completed',
      writes: BigInt.from(4),
      retransmissions: BigInt.zero,
      rawBytes: BigInt.from(192000),
      encodedBytes: BigInt.from(12000),
      transferUs: BigInt.from(10000),
      refreshUs: BigInt.from(10000),
      e2EUs: BigInt.from(20000),
      error: null,
    );
  }

  @override
  Future<frb_ble.ProbedDisplayConfig> probeTag({
    required BigInt jobId,
    required String host,
    required int port,
    required String deviceKey,
  }) async => frb_ble.ProbedDisplayConfig(
    deviceKey: deviceKey,
    configReadOk: true,
    panelWidth: 800,
    panelHeight: 480,
    colorSchemeWire: 4,
    hasCalibration: false,
    driveModes: const [],
    activeWidthMm: 0,
    activeHeightMm: 0,
    screenDiagonalTenthsInch: 0,
    displayCount: 1,
  );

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
  }) async => frb_fleet.FleetClaimActionResult(
    hardwareKey: deviceKey,
    outcome: 'completed',
    claimState: 'claimed',
    needsRebootAfterWrite: false,
    message: 'ok',
  );

  Future<void> dispose() => progressCtrl.close();
}

class _DirectRgbaRecordingBle extends BleBridgeController {
  _DirectRgbaRecordingBle({required super.driver})
    : super(registryStore: SessionOnlyDeviceStore(), simulated: false);

  Uint8List? lastDirectRgba;
  Uint8List? lastEncodedImage;
  int sendUploadWithRouteCalls = 0;
  int sendTestPatternCalls = 0;

  @override
  Future<frb_ble.TransferSessionReport?> sendUploadWithRoute({
    String? deviceKeyOverride,
    String refreshMode = 'full',
    String algorithm = 'burkes',
    int colorSchemeWire = 0xFF,
    int? driveMode,
    Uint8List? rgba,
    int? rgbaWidth,
    int? rgbaHeight,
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
    sendUploadWithRouteCalls += 1;
    lastDirectRgba = rgba;
    lastEncodedImage = encodedImage;
    return frb_ble.TransferSessionReport(
      jobId: BigInt.one,
      connectionId: BigInt.one,
      deviceKey: deviceKeyOverride ?? 'AA:BB:CC:DD:EE:77',
      simulated: true,
      attMtu: 247,
      maxWriteValue: 244,
      maxWriteNrValue: 244,
      configReadOk: true,
      panelWidth: 8,
      panelHeight: 6,
      colorSchemeWire: 4,
      compressedUpload: true,
      outcome: 'completed',
      writes: BigInt.one,
      retransmissions: BigInt.zero,
      rawBytes: BigInt.from(48),
      encodedBytes: BigInt.from(32),
      transferUs: BigInt.from(1000),
      refreshUs: BigInt.from(1000),
      e2EUs: BigInt.from(2000),
      error: null,
    );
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
  }) async {
    sendTestPatternCalls += 1;
    lastEncodedImage = encodedImage;
    return super.sendTestPattern(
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
    );
  }
}

void main() {
  final libPath = _locateDebugBridgeLib();
  final extLib = libPath != null ? ExternalLibrary.open(libPath) : null;

  group('OD-196/OD-197 Track 1: TransportLeaseState, stages, cancel & direct RGBA', () {
    test(
      'TransportAttempt seals lease lifecycle with compatibility getters',
      () {
        final attempt = TransportAttempt(
          attemptId: BigInt.one,
          requestedKey: 'AA:BB:CC:DD:EE:01',
          canonicalTargetId: 'AA:BB:CC:DD:EE:01',
          routeKind: 'ble',
          isProbe: false,
        );
        expect(attempt.leaseState, isA<TransportLeaseNotAcquired>());
        expect(attempt.leaseAcquired, isFalse);
        expect(attempt.leaseReleased, isFalse);

        attempt.markLeaseAcquired();
        expect(attempt.leaseState, isA<TransportLeaseHeld>());
        expect(attempt.leaseAcquired, isTrue);
        expect(attempt.leaseReleased, isFalse);

        attempt.markLeaseReleased();
        expect(attempt.leaseState, isA<TransportLeaseReleased>());
        expect(attempt.leaseAcquired, isTrue);
        expect(attempt.leaseReleased, isTrue);
      },
    );

    test(
      'BLE upload emits monotonic connecting (0.05) -> negotiating (0.12) and clears latestProgress in finally',
      () async {
        expect(extLib, isNotNull, reason: 'build od-bridge before running');
        final connectGate = Completer<void>();
        final discoverGate = Completer<void>();
        final driver = _StageBleDriver()
          ..connectGate = connectGate
          ..discoverGate = discoverGate;
        final ctrl = BleBridgeController(
          driver: driver,
          simulated: true,
          externalLibrary: extLib,
          registryStore: SessionOnlyDeviceStore(),
          ownerFencingChannel: const UnsupportedPlatformTransportOwnerFencing(),
        );
        addTearDown(() async {
          if (!connectGate.isCompleted) connectGate.complete();
          if (!discoverGate.isCompleted) discoverGate.complete();
          await ctrl.close();
          ctrl.dispose();
          await driver.dispose();
        });

        const mac = 'AA:BB:CC:DD:97:01';
        final claimRes = await ctrl.registry.execute(
          ClaimTargetCommand(deviceKey: mac),
        );
        await ctrl.registry.execute(
          ApplyProbeMetadataCommand(
            deviceKey: mac,
            expectedMembershipGeneration: claimRes.membershipGeneration!,
            config: const frb_ble.ProbedDisplayConfig(
              deviceKey: mac,
              configReadOk: true,
              panelWidth: 8,
              panelHeight: 6,
              colorSchemeWire: 0,
              hasCalibration: false,
              driveModes: [],
              activeWidthMm: 0,
              activeHeightMm: 0,
              screenDiagonalTenthsInch: 0,
              displayCount: 1,
            ),
          ),
        );

        final seen = <(String, double)>[];
        ctrl.addListener(() {
          final p = ctrl.progressForDevice(mac);
          if (p != null) {
            final pair = (p.stage, p.fraction);
            if (seen.isEmpty || seen.last != pair) {
              seen.add(pair);
            }
          }
        });

        final uploadFuture = ctrl.sendUploadWithRoute(
          deviceKeyOverride: mac,
          rgba: Uint8List(8 * 6 * 4),
          routePreference: TransportRoutePreference.ble,
        );

        // Wait until BLE connect gate is hit -> must emit connecting (0.05).
        await Future<void>.delayed(const Duration(milliseconds: 30));
        expect(ctrl.progressForDevice(mac)?.stage, 'connecting');
        expect(ctrl.progressForDevice(mac)?.fraction, closeTo(0.05, 1e-6));
        expect(ctrl.latestProgress?.stage, 'connecting');

        // Release connect -> hits discoverGate -> must emit negotiating (0.12).
        connectGate.complete();
        await Future<void>.delayed(const Duration(milliseconds: 30));
        expect(ctrl.progressForDevice(mac)?.stage, 'negotiating');
        expect(ctrl.progressForDevice(mac)?.fraction, closeTo(0.12, 1e-6));

        // Release discover -> completes simulated upload.
        discoverGate.complete();
        final report = await uploadFuture;
        expect(report?.outcome, 'completed');

        // Monotonic sequence check.
        expect(seen.first, ('connecting', 0.05));
        expect(seen[1], ('negotiating', 0.12));
        for (var i = 1; i < seen.length; i++) {
          expect(
            seen[i].$2,
            greaterThanOrEqualTo(seen[i - 1].$2),
            reason: 'progress fraction regressed from ${seen[i - 1]} to ${seen[i]}',
          );
        }

        // Finally clears both per-device progress and latestProgress.
        expect(ctrl.progressForDevice(mac), isNull);
        expect(ctrl.latestProgress, isNull);
      },
    );

    test(
      'sendUpload normalizes cancelled disconnect error report to outcome=cancelled, error=null without cache loss',
      () async {
        expect(extLib, isNotNull, reason: 'build od-bridge before running');
        final driver = _StageBleDriver();
        final uploadCompleter = Completer<frb_ble.TransferSessionReport>();
        final lan = _ControllableLanAdapter()
          ..uploadCompleter = uploadCompleter;
        final ctrl = BleBridgeController(
          driver: driver,
          simulated: true,
          externalLibrary: extLib,
          registryStore: SessionOnlyDeviceStore(),
          lanAdapter: lan,
          ownerFencingChannel: const UnsupportedPlatformTransportOwnerFencing(),
        );
        addTearDown(() async {
          await ctrl.close();
          ctrl.dispose();
          await lan.dispose();
          await driver.dispose();
        });

        const mac = 'AA:BB:CC:DD:97:02';
        final ep = LanEndpoint.tryParse(
          '192.168.1.97',
          2446,
          linkClass: LanLinkClass.wifi,
        )!;
        final claimRes = await ctrl.registry.execute(
          ClaimTargetCommand(
            deviceKey: mac,
            hardwareId: mac,
            manualLanEndpoint: ep,
          ),
        );
        await ctrl.registry.execute(
          ApplyProbeMetadataCommand(
            deviceKey: mac,
            expectedMembershipGeneration: claimRes.membershipGeneration!,
            config: const frb_ble.ProbedDisplayConfig(
              deviceKey: mac,
              configReadOk: true,
              panelWidth: 800,
              panelHeight: 480,
              colorSchemeWire: 4,
              hasCalibration: false,
              driveModes: [],
              activeWidthMm: 0,
              activeHeightMm: 0,
              screenDiagonalTenthsInch: 0,
              displayCount: 1,
            ),
          ),
        );

        final uploadFuture = ctrl.sendUploadWithRoute(
          deviceKeyOverride: mac,
          routePreference: TransportRoutePreference.lan,
        );
        await Future<void>.delayed(const Duration(milliseconds: 25));

        final activeJobId = ctrl.progressForDevice(mac)!.jobId;
        // Emit mid-upload progress at 0.61, then cancel!
        lan.progressCtrl.add(
          frb_ble.TransferProgressEvent(
            jobId: activeJobId,
            stage: 'uploading',
            fraction: 0.61,
            bytesSent: BigInt.from(12000),
            bytesAcked: BigInt.from(10000),
            totalBytes: BigInt.from(20000),
            writes: BigInt.from(59),
            elapsedMs: BigInt.from(400),
            panelWidth: 800,
            panelHeight: 480,
            colorSchemeWire: 4,
          ),
        );
        await Future<void>.delayed(const Duration(milliseconds: 10));
        expect(ctrl.progressForDevice(mac)?.fraction, closeTo(0.61, 1e-6));

        // User cancels while LAN upload is in flight.
        final cancelFuture = ctrl.cancelUpload(deviceKey: mac);

        // Simulate disconnect beating Rust's cancel_flag poll and returning an
        // error report with raw disconnect trace!
        uploadCompleter.complete(
          frb_ble.TransferSessionReport(
            jobId: activeJobId,
            connectionId: BigInt.one,
            deviceKey: mac,
            simulated: true,
            attMtu: null,
            maxWriteValue: 1400,
            maxWriteNrValue: 1400,
            configReadOk: false,
            panelWidth: 0,
            panelHeight: 0,
            colorSchemeWire: 0xFF,
            compressedUpload: false,
            outcome: 'error',
            writes: BigInt.from(59),
            retransmissions: BigInt.zero,
            rawBytes: BigInt.zero,
            encodedBytes: BigInt.zero,
            transferUs: BigInt.zero,
            refreshUs: BigInt.zero,
            e2EUs: BigInt.zero,
            error: 'Transport("disconnected") (writes=59, trace=[raw])',
          ),
        );

        final report = await uploadFuture;
        await cancelFuture;

        expect(report, isNotNull);
        expect(report!.outcome, 'cancelled');
        expect(report.error, isNull);
        expect(ctrl.lastError, isNull);
        expect(ctrl.hasUncertainUpload(mac), isFalse);
        expect(ctrl.reportForDevice(mac)?.outcome, 'cancelled');
        expect(ctrl.reportForDevice(mac)?.error, isNull);
        // Cached config must survive cancelled disconnect untouched.
        expect(ctrl.cachedConfigFor(mac)?.panelWidth, 800);
        expect(ctrl.cachedConfigFor(mac)?.panelHeight, 480);
        expect(ctrl.latestProgress, isNull);
      },
    );

    test(
      'LAN upload preserves last progress fraction (never overwrites with 0.25) on error terminal',
      () async {
        expect(extLib, isNotNull, reason: 'build od-bridge before running');
        final driver = _StageBleDriver();
        final uploadCompleter = Completer<frb_ble.TransferSessionReport>();
        final lan = _ControllableLanAdapter()
          ..uploadCompleter = uploadCompleter;
        final ctrl = BleBridgeController(
          driver: driver,
          simulated: true,
          externalLibrary: extLib,
          registryStore: SessionOnlyDeviceStore(),
          lanAdapter: lan,
          ownerFencingChannel: const UnsupportedPlatformTransportOwnerFencing(),
        );
        addTearDown(() async {
          await ctrl.close();
          ctrl.dispose();
          await lan.dispose();
          await driver.dispose();
        });

        const mac = 'AA:BB:CC:DD:97:03';
        final ep = LanEndpoint.tryParse(
          '192.168.1.98',
          2446,
          linkClass: LanLinkClass.wifi,
        )!;
        await ctrl.registry.execute(
          ClaimTargetCommand(
            deviceKey: mac,
            hardwareId: mac,
            manualLanEndpoint: ep,
          ),
        );

        final seen = <frb_ble.TransferProgressEvent>[];
        ctrl.addListener(() {
          final p = ctrl.progressForDevice(mac);
          if (p != null) {
            seen.add(p);
          }
        });

        final uploadFuture = ctrl.sendUploadWithRoute(
          deviceKeyOverride: mac,
          routePreference: TransportRoutePreference.lan,
        );
        await Future<void>.delayed(const Duration(milliseconds: 25));

        final activeJobId = ctrl.progressForDevice(mac)!.jobId;
        expect(seen.first.stage, 'connecting');
        expect(seen.first.fraction, closeTo(0.05, 1e-6));

        // Emit uploading at 0.72, then a backwards 0.12 event (must be clamped!).
        lan.progressCtrl.add(
          frb_ble.TransferProgressEvent(
            jobId: activeJobId,
            stage: 'uploading',
            fraction: 0.72,
            bytesSent: BigInt.from(15000),
            bytesAcked: BigInt.from(14000),
            totalBytes: BigInt.from(20000),
            writes: BigInt.from(20),
            elapsedMs: BigInt.from(300),
            panelWidth: 800,
            panelHeight: 480,
            colorSchemeWire: 4,
          ),
        );
        lan.progressCtrl.add(
          frb_ble.TransferProgressEvent(
            jobId: activeJobId,
            stage: 'connecting',
            fraction: 0.12,
            bytesSent: BigInt.zero,
            bytesAcked: BigInt.zero,
            totalBytes: BigInt.zero,
            writes: BigInt.zero,
            elapsedMs: BigInt.from(310),
            panelWidth: 800,
            panelHeight: 480,
            colorSchemeWire: 4,
          ),
        );
        await Future<void>.delayed(const Duration(milliseconds: 15));
        expect(ctrl.progressForDevice(mac)?.fraction, closeTo(0.72, 1e-6));

        // Complete with non-completed error terminal -> must stay at 0.72, NOT 0.25!
        uploadCompleter.complete(
          frb_ble.TransferSessionReport(
            jobId: activeJobId,
            connectionId: BigInt.one,
            deviceKey: mac,
            simulated: true,
            attMtu: null,
            maxWriteValue: 1400,
            maxWriteNrValue: 1400,
            configReadOk: true,
            panelWidth: 800,
            panelHeight: 480,
            colorSchemeWire: 4,
            compressedUpload: true,
            outcome: 'error',
            writes: BigInt.from(20),
            retransmissions: BigInt.zero,
            rawBytes: BigInt.from(20000),
            encodedBytes: BigInt.from(10000),
            transferUs: BigInt.from(300000),
            refreshUs: BigInt.zero,
            e2EUs: BigInt.from(350000),
            error: 'socket reset',
          ),
        );

        final report = await uploadFuture;
        expect(report?.outcome, 'error');
        expect(seen.last.stage, 'error');
        expect(seen.last.fraction, closeTo(0.72, 1e-6));
        expect(seen.last.bytesSent, BigInt.from(15000));
        expect(seen.last.bytesAcked, BigInt.from(14000));
        expect(seen.last.totalBytes, BigInt.from(20000));
        expect(ctrl.latestProgress, isNull);
      },
    );

    test(
      'PhotoEditorController.sendPreCroppedFrame bypasses encodeRgbaToPng on matching BLE target',
      () async {
        final driver = _StageBleDriver();
        final ble = _DirectRgbaRecordingBle(driver: driver);
        final intake = ImageIntakeController(
          driver: const NoopImageIntakeDriver(),
        );
        const mac = 'AA:BB:CC:DD:97:04';
        final claimRes = await ble.registry.execute(
          ClaimTargetCommand(deviceKey: mac),
        );
        await ble.registry.execute(
          ApplyProbeMetadataCommand(
            deviceKey: mac,
            expectedMembershipGeneration: claimRes.membershipGeneration!,
            config: const frb_ble.ProbedDisplayConfig(
              deviceKey: mac,
              configReadOk: true,
              panelWidth: 8,
              panelHeight: 6,
              colorSchemeWire: 4,
              hasCalibration: false,
              driveModes: [],
              activeWidthMm: 0,
              activeHeightMm: 0,
              screenDiagonalTenthsInch: 0,
              displayCount: 1,
            ),
          ),
        );

        final editor = PhotoEditorController(
          ble: ble,
          intake: intake,
          initialDeviceKey: mac,
          debounce: Duration.zero,
          enableAlgorithmThumbnails: false,
          listTonePresets: () async => const [],
        );
        addTearDown(() async {
          editor.dispose();
          intake.dispose();
          await ble.close();
          ble.dispose();
          await driver.dispose();
        });

        expect(ble.canSendDirectRgba(mac, width: 8, height: 6), isTrue);
        expect(ble.canSendDirectRgba(mac, width: 16, height: 12), isFalse);

        final rgba = Uint8List(8 * 6 * 4);
        final report = await editor.sendPreCroppedFrame(
          width: 8,
          height: 6,
          croppedRgba: rgba,
          previewRgba: rgba,
          fingerprintHex: 'deadbeef',
        );

        expect(report?.outcome, 'completed');
        expect(ble.sendUploadWithRouteCalls, 1);
        expect(ble.sendTestPatternCalls, 0);
        expect(ble.lastDirectRgba, same(rgba));
        expect(ble.lastEncodedImage, isNull);
      },
    );

    test(
      'sendUpload normalizes raw transport exception during cancelled upload to cancelled without error',
      () async {
        expect(extLib, isNotNull, reason: 'build od-bridge before running');
        final driver = _StageBleDriver();
        final uploadCompleter = Completer<frb_ble.TransferSessionReport>();
        final lan = _ControllableLanAdapter()
          ..uploadCompleter = uploadCompleter;
        final ctrl = BleBridgeController(
          driver: driver,
          simulated: true,
          externalLibrary: extLib,
          registryStore: SessionOnlyDeviceStore(),
          lanAdapter: lan,
          ownerFencingChannel: const UnsupportedPlatformTransportOwnerFencing(),
        );
        addTearDown(() async {
          await ctrl.close();
          ctrl.dispose();
          await lan.dispose();
          await driver.dispose();
        });

        const mac = 'AA:BB:CC:DD:97:05';
        final ep = LanEndpoint.tryParse(
          '192.168.1.99',
          2446,
          linkClass: LanLinkClass.wifi,
        )!;
        await ctrl.registry.execute(
          ClaimTargetCommand(
            deviceKey: mac,
            hardwareId: mac,
            manualLanEndpoint: ep,
          ),
        );

        final uploadFuture = ctrl.sendUploadWithRoute(
          deviceKeyOverride: mac,
          routePreference: TransportRoutePreference.lan,
        );
        await Future<void>.delayed(const Duration(milliseconds: 25));

        final cancelFuture = ctrl.cancelUpload(deviceKey: mac);
        uploadCompleter.completeError(
          StateError('Transport("disconnected") (writes=12, trace=[raw])'),
        );

        final report = await uploadFuture;
        await cancelFuture;

        expect(report?.outcome, 'cancelled');
        expect(report?.error, isNull);
        expect(ctrl.lastError, isNull);
        expect(ctrl.reportForDevice(mac)?.outcome, 'cancelled');
        expect(ctrl.reportForDevice(mac)?.error, isNull);
        expect(ctrl.latestProgress, isNull);
      },
    );

    test(
      'sendUploadWithRoute lazily encodes rgba to PNG on unprobed LAN target (knownWidth == 0)',
      () async {
        expect(extLib, isNotNull, reason: 'build od-bridge before running');
        final driver = _StageBleDriver();
        final lan = _ControllableLanAdapter();
        final ctrl = BleBridgeController(
          driver: driver,
          simulated: false,
          externalLibrary: extLib,
          registryStore: SessionOnlyDeviceStore(),
          lanAdapter: lan,
          ownerFencingChannel: const UnsupportedPlatformTransportOwnerFencing(),
        );
        addTearDown(() async {
          await ctrl.close();
          ctrl.dispose();
          await lan.dispose();
          await driver.dispose();
        });

        const mac = 'AA:BB:CC:DD:97:06';
        final ep = LanEndpoint.tryParse(
          '192.168.1.100',
          2446,
          linkClass: LanLinkClass.wifi,
        )!;
        // Claim with NO cached ProbedDisplayConfig (knownWidth == 0).
        await ctrl.registry.execute(
          ClaimTargetCommand(
            deviceKey: mac,
            hardwareId: mac,
            manualLanEndpoint: ep,
          ),
        );

        final rgba = Uint8List(8 * 6 * 4);
        final report = await ctrl.sendUploadWithRoute(
          deviceKeyOverride: mac,
          rgba: rgba,
          rgbaWidth: 8,
          rgbaHeight: 6,
          routePreference: TransportRoutePreference.lan,
        );

        expect(report?.outcome, 'completed');
        expect(lan.lastEncodedImage, isNotNull);
        expect(lan.lastEncodedImage!.length, greaterThan(8));
        // PNG magic header: 0x89 'P' 'N' 'G'
        expect(lan.lastEncodedImage!.sublist(0, 4), [0x89, 0x50, 0x4E, 0x47]);
      },
    );

    test(
      'cancel racing post-WRITE_END uncertain outcome preserves uncertain and marks hasUncertainUpload',
      () async {
        expect(extLib, isNotNull, reason: 'build od-bridge before running');
        final driver = _StageBleDriver();
        final uploadCompleter = Completer<frb_ble.TransferSessionReport>();
        final lan = _ControllableLanAdapter()
          ..uploadCompleter = uploadCompleter;
        final ctrl = BleBridgeController(
          driver: driver,
          simulated: true,
          externalLibrary: extLib,
          registryStore: SessionOnlyDeviceStore(),
          lanAdapter: lan,
          ownerFencingChannel: const UnsupportedPlatformTransportOwnerFencing(),
        );
        addTearDown(() async {
          await ctrl.close();
          ctrl.dispose();
          await lan.dispose();
          await driver.dispose();
        });

        const mac = 'AA:BB:CC:DD:97:07';
        final ep = LanEndpoint.tryParse(
          '192.168.1.101',
          2446,
          linkClass: LanLinkClass.wifi,
        )!;
        await ctrl.registry.execute(
          ClaimTargetCommand(
            deviceKey: mac,
            hardwareId: mac,
            manualLanEndpoint: ep,
          ),
        );

        final uploadFuture = ctrl.sendUploadWithRoute(
          deviceKeyOverride: mac,
          routePreference: TransportRoutePreference.lan,
        );
        await Future<void>.delayed(const Duration(milliseconds: 25));
        final activeJobId = ctrl.progressForDevice(mac)!.jobId;

        final cancelFuture = ctrl.cancelUpload(deviceKey: mac);
        uploadCompleter.complete(
          frb_ble.TransferSessionReport(
            jobId: activeJobId,
            connectionId: BigInt.one,
            deviceKey: mac,
            simulated: true,
            attMtu: null,
            maxWriteValue: 1400,
            maxWriteNrValue: 1400,
            configReadOk: true,
            panelWidth: 800,
            panelHeight: 480,
            colorSchemeWire: 4,
            compressedUpload: true,
            outcome: 'uncertain',
            writes: BigInt.from(59),
            retransmissions: BigInt.zero,
            rawBytes: BigInt.from(20000),
            encodedBytes: BigInt.from(10000),
            transferUs: BigInt.from(300000),
            refreshUs: BigInt.zero,
            e2EUs: BigInt.from(350000),
            error: 'UncertainOutcome: disconnected after WRITE_END',
          ),
        );

        final report = await uploadFuture;
        await cancelFuture;

        expect(report?.outcome, 'uncertain');
        expect(ctrl.hasUncertainUpload(mac), isTrue);
        expect(ctrl.reportForDevice(mac)?.outcome, 'uncertain');
      },
    );
  });
}
