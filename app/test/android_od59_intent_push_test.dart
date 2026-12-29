// ignore_for_file: deprecated_member_use
import 'dart:async';
import 'dart:convert';
import 'dart:ui' as ui;

import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:opendisplay_studio/main.dart';
import 'package:opendisplay_studio/src/android/android_intent_push_bridge.dart';
import 'package:opendisplay_studio/src/ble/remembered_device_store.dart';
import 'package:opendisplay_studio/src/ble/universal_ble_adapter.dart';
import 'package:opendisplay_studio/src/bridge/studio_bridge.dart';
import 'package:opendisplay_studio/src/intake/image_intake.dart';
import 'package:opendisplay_studio/src/platform/studio_platform_config.dart';
import 'package:opendisplay_studio/src/platform/web_indexed_db.dart';
import 'package:opendisplay_studio/src/rust/api.dart' as frb;
import 'package:opendisplay_studio/src/rust/ble.dart' as frb_ble;
import 'package:opendisplay_studio/src/rust/odl_preview.dart' as frb_odl;
import 'package:opendisplay_studio/src/shell/last_sent_preview_store.dart';

Uint8List _validPngBytes({int seed = 1}) => Uint8List.fromList([
  0x89,
  0x50,
  0x4E,
  0x47,
  0x0D,
  0x0A,
  0x1A,
  0x0A,
  0x00,
  0x00,
  0x00,
  0x0D,
  0x49,
  0x48,
  0x44,
  0x52,
  seed & 0xFF,
  (seed >> 8) & 0xFF,
  0x01,
  0x02,
]);

Uint8List _validJpegBytes({int seed = 7}) => Uint8List.fromList([
  0xFF,
  0xD8,
  0xFF,
  0xE0,
  0x00,
  0x10,
  0x4A,
  0x46,
  0x49,
  0x46,
  seed & 0xFF,
]);

String _sampleOdlJson({String text = 'Hello Studio'}) => jsonEncode({
  'background': 'white',
  'elements': [
    {'type': 'text', 'x': 12, 'y': 16, 'value': text, 'size': 24},
    {'type': 'rectangle', 'x': 0, 'y': 0, 'x_end': 100, 'y_end': 40},
  ],
});

class _NoopBleDriver implements BlePlatformDriver {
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
  Future<BleAdapterStatus> ensureReady({
    bool requestPermissions = true,
  }) async => BleAdapterStatus.ready;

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
    serviceUuid: UniversalBlePlatformDriver.openDisplayServiceUuid,
    characteristicUuid: UniversalBlePlatformDriver.openDisplayServiceUuid,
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

class _RecordedUploadCall {
  const _RecordedUploadCall({
    required this.deviceKeyOverride,
    required this.refreshMode,
    required this.algorithm,
    required this.colorSchemeWire,
    required this.encodedImage,
    required this.rgba,
    required this.rgbaWidth,
    required this.rgbaHeight,
    required this.trigger,
  });

  final String? deviceKeyOverride;
  final String refreshMode;
  final String algorithm;
  final int colorSchemeWire;
  final Uint8List? encodedImage;
  final Uint8List? rgba;
  final int? rgbaWidth;
  final int? rgbaHeight;
  final String trigger;
}

class _RecordingIntentPushBle extends BleBridgeController {
  _RecordingIntentPushBle({required List<frb_ble.DiscoveredDisplay> tags})
    : _tags = List<frb_ble.DiscoveredDisplay>.from(tags),
      super(
        driver: _NoopBleDriver(),
        registryStore: SessionOnlyDeviceStore(),
        simulated: false,
      );

  final List<frb_ble.DiscoveredDisplay> _tags;
  final List<_RecordedUploadCall> uploadCalls = [];
  String nextOutcome = 'completed';
  String? nextError;

  @override
  List<frb_ble.DiscoveredDisplay> get visibleTags => List.unmodifiable(_tags);

  @override
  frb_ble.DiscoveredDisplay? get selectedTag =>
      _tags.isEmpty ? null : _tags.first;

  @override
  Future<void> loadRememberedDevices() async {}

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
    uploadCalls.add(
      _RecordedUploadCall(
        deviceKeyOverride: deviceKeyOverride,
        refreshMode: refreshMode,
        algorithm: algorithm,
        colorSchemeWire: colorSchemeWire,
        encodedImage: encodedImage,
        rgba: rgba,
        rgbaWidth: rgbaWidth,
        rgbaHeight: rgbaHeight,
        trigger: trigger,
      ),
    );
    return frb_ble.TransferSessionReport(
      jobId: BigInt.from(uploadCalls.length),
      connectionId: BigInt.one,
      deviceKey: deviceKeyOverride ?? selectedTag?.deviceKey ?? 'unknown',
      simulated: true,
      attMtu: 247,
      maxWriteValue: 244,
      maxWriteNrValue: 244,
      configReadOk: true,
      panelWidth: rgbaWidth ?? 296,
      panelHeight: rgbaHeight ?? 128,
      colorSchemeWire: colorSchemeWire == 0xFF ? 1 : colorSchemeWire,
      compressedUpload: true,
      outcome: nextOutcome,
      writes: BigInt.one,
      retransmissions: BigInt.zero,
      rawBytes: BigInt.from(encodedImage?.length ?? rgba?.length ?? 0),
      encodedBytes: BigInt.from(64),
      transferUs: BigInt.from(1000),
      refreshUs: BigInt.from(1000),
      e2EUs: BigInt.from(2000),
      error: nextError,
    );
  }
}

class _StubStudioBridge implements StudioBridge {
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
        previewRgba: Uint8List(req.width * req.height * 4),
        canonicalPixels: Uint8List(req.width * req.height),
        fingerprintHex: '00000000',
        paletteId: 'bw',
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
    outcome: 'ok',
    rawBytes: BigInt.zero,
    encodedBytes: BigInt.zero,
    writes: BigInt.zero,
    retransmissions: BigInt.zero,
    transferUs: BigInt.zero,
    refreshUs: BigInt.zero,
    e2EUs: BigInt.zero,
  );
}

frb_ble.DiscoveredDisplay _makeTag(String key, String name) =>
    frb_ble.DiscoveredDisplay(
      deviceKey: key,
      localName: name,
      rssi: -52,
      batteryMv: 3000,
      hasMsd: true,
      scanGeneration: BigInt.one,
    );

Future<Object?> _invokeIntentPushChannel(
  WidgetTester tester,
  String method,
  Object? arguments,
) async {
  const codec = StandardMethodCodec();
  final completer = Completer<ByteData?>();
  await tester.binding.defaultBinaryMessenger.handlePlatformMessage(
    kAndroidIntentPushChannelName,
    codec.encodeMethodCall(MethodCall(method, arguments)),
    completer.complete,
  );
  final rawReply = await completer.future;
  if (rawReply == null) return null;
  return codec.decodeEnvelope(rawReply);
}

void main() {
  group('parseAndroidPushPayload unit tests (OD-59)', () {
    test(
      'parses valid pushImage payload with dither alias and refresh mode',
      () {
        final png = _validPngBytes(seed: 11);
        final res = parseAndroidPushPayload({
          'image_bytes': png,
          'device_id': '  AA:BB:CC:DD:EE:01  ',
          'dither_mode': 'Floyd-Steinberg',
          'refresh_mode': 'FAST',
        }, methodHint: 'image');

        expect(res, isA<AndroidPushParseOk>());
        final req = (res as AndroidPushParseOk).request;
        expect(req, isA<AndroidPushImageRequest>());
        final img = req as AndroidPushImageRequest;
        expect(img.imageBytes, png);
        expect(img.deviceId, 'AA:BB:CC:DD:EE:01');
        expect(img.ditherPreset, 'floyd_steinberg');
        expect(img.refreshMode, 'fast');
        expect(img.source, 'intent');
      },
    );

    test('parses valid pushOdl payload and converts to OdlPreviewRequest', () {
      final odlJson = _sampleOdlJson(text: 'Kitchen 21C');
      final res = parseAndroidPushPayload({
        'odl_json': odlJson,
        'device_id': 'Kitchen Tag',
        'refresh_mode': 'partial',
      }, methodHint: 'odl');

      expect(res, isA<AndroidPushParseOk>());
      final req = (res as AndroidPushParseOk).request;
      expect(req, isA<AndroidPushOdlRequest>());
      final odl = req as AndroidPushOdlRequest;
      expect(odl.deviceId, 'Kitchen Tag');
      expect(odl.refreshMode, 'partial');
      expect(odl.source, 'intent');

      final previewReq = buildOdlPreviewRequestFromJson(
        odl.parsedOdl,
        defaultWidth: 296,
        defaultHeight: 128,
        defaultColorSchemeWire: 1,
      );
      expect(previewReq.width, 296);
      expect(previewReq.height, 128);
      expect(previewReq.colorSchemeWire, 1);
      expect(previewReq.background, 'white');
      expect(previewReq.elements.length, 2);
      expect(previewReq.elements.first.kind, 'text');
      expect(previewReq.elements.first.text, 'Kitchen 21C');
      expect(previewReq.elements.last.kind, 'rectangle');
      expect(previewReq.elements.last.xEnd, 100);
    });

    test('parses Tasker FIRE_SETTING bundles for both image and odl', () {
      final imgRes = parseAndroidPushPayload({
        'action_type': 'image',
        'device_id': 'AA:BB:CC:DD:EE:01',
        'image_bytes': _validJpegBytes(seed: 3),
        'dither_preset': 'atkinson',
        'refresh_mode': 'full',
      });
      expect(imgRes, isA<AndroidPushParseOk>());
      final img =
          (imgRes as AndroidPushParseOk).request as AndroidPushImageRequest;
      expect(img.source, 'tasker');
      expect(img.deviceId, 'AA:BB:CC:DD:EE:01');
      expect(img.ditherPreset, 'atkinson');

      final odlRes = parseAndroidPushPayload({
        'action_type': 'odl',
        'device_id': 'Kitchen Tag',
        'odl_json': _sampleOdlJson(),
        'refresh_mode': 'fast',
      });
      expect(odlRes, isA<AndroidPushParseOk>());
      final odl =
          (odlRes as AndroidPushParseOk).request as AndroidPushOdlRequest;
      expect(odl.source, 'tasker');
      expect(odl.deviceId, 'Kitchen Tag');
      expect(odl.refreshMode, 'fast');
    });

    test('P1-1: rejects missing or blank device_id instead of falling back to selectedTag', () {
      final missingImg = parseAndroidPushPayload({
        'image_bytes': _validPngBytes(),
      }, methodHint: 'image');
      expect(missingImg, isA<AndroidPushParseError>());
      expect((missingImg as AndroidPushParseError).status, 'missing_device_id');

      final blankOdl = parseAndroidPushPayload({
        'device_id': '   ',
        'odl_json': _sampleOdlJson(),
      }, methodHint: 'odl');
      expect(blankOdl, isA<AndroidPushParseError>());
      expect((blankOdl as AndroidPushParseError).status, 'missing_device_id');
    });

    test(
      'rejects oversized image (> 16 MiB) and oversized ODL (> 256 KiB)',
      () {
        final oversizedImg = Uint8List(kAndroidPushMaxImageBytes + 1);
        oversizedImg.setRange(0, 8, [
          0x89,
          0x50,
          0x4E,
          0x47,
          0x0D,
          0x0A,
          0x1A,
          0x0A,
        ]);
        final imgRes = parseAndroidPushPayload({
          'device_id': 'AA:BB:CC:DD:EE:01',
          'image_bytes': oversizedImg,
        }, methodHint: 'image');
        expect(imgRes, isA<AndroidPushParseError>());
        expect((imgRes as AndroidPushParseError).status, 'payload_too_large');

        final hugeText = 'x' * (kAndroidPushMaxOdlJsonBytes + 1);
        final oversizedOdl = jsonEncode({
          'elements': [
            {'type': 'text', 'x': 0, 'y': 0, 'value': hugeText},
          ],
        });
        final odlRes = parseAndroidPushPayload({
          'device_id': 'AA:BB:CC:DD:EE:01',
          'odl_json': oversizedOdl,
        }, methodHint: 'odl');
        expect(odlRes, isA<AndroidPushParseError>());
        expect((odlRes as AndroidPushParseError).status, 'payload_too_large');
      },
    );

    test('rejects malformed, empty, and invalid-option payloads', () {
      expect(
        (parseAndroidPushPayload({
          'device_id': 'AA:BB:CC:DD:EE:01',
        }, methodHint: 'image') as AndroidPushParseError).status,
        'empty_image',
      );
      expect(
        (parseAndroidPushPayload({
          'device_id': 'AA:BB:CC:DD:EE:01',
          'image_bytes': Uint8List.fromList([0x01, 0x02, 0x03, 0x04]),
        }, methodHint: 'image') as AndroidPushParseError).status,
        'invalid_image_format',
      );
      expect(
        (parseAndroidPushPayload({
          'device_id': 'AA:BB:CC:DD:EE:01',
          'image_bytes': _validPngBytes(),
          'dither_preset': 'bogus_algo',
        }, methodHint: 'image') as AndroidPushParseError).status,
        'invalid_dither_preset',
      );
      expect(
        (parseAndroidPushPayload({
          'device_id': 'AA:BB:CC:DD:EE:01',
          'image_bytes': _validPngBytes(),
          'refresh_mode': 'warp_speed',
        }, methodHint: 'image') as AndroidPushParseError).status,
        'invalid_refresh_mode',
      );
      expect(
        (parseAndroidPushPayload({
          'device_id': 'AA:BB:CC:DD:EE:01',
          'odl_json': '{not valid json',
        }, methodHint: 'odl') as AndroidPushParseError).status,
        'invalid_odl_json',
      );
      expect(
        (parseAndroidPushPayload({
          'device_id': 'AA:BB:CC:DD:EE:01',
          'odl_json': '{"elements": []}',
        }, methodHint: 'odl') as AndroidPushParseError).status,
        'invalid_odl_schema',
      );
      expect(
        (parseAndroidPushPayload({
          'device_id': 'AA:BB:CC:DD:EE:01',
          'odl_json': '{"elements": [{"type": "video"}]}',
        }, methodHint: 'odl') as AndroidPushParseError).status,
        'invalid_odl_schema',
      );
      expect(
        (parseAndroidPushPayload({
          'device_id': 'AA:BB:CC:DD:EE:01',
          'action_type': 'explode',
        }) as AndroidPushParseError).status,
        'invalid_action',
      );
      expect(
        (parseAndroidPushPayload({
          'image_bytes': _validPngBytes(),
          'device_id': 'a' * (kAndroidPushMaxDeviceIdLength + 1),
        }, methodHint: 'image') as AndroidPushParseError).status,
        'invalid_device_id',
      );
    });
  });

  group(
    'OpenDisplayStudioApp Android intent_push channel integration (OD-59)',
    () {
      testWidgets(
        'routes ACTION_PUSH_IMAGE, ACTION_PUSH_ODL, and Tasker FIRE_SETTING, rejects bad payloads before device I/O, and cleans up on teardown',
        (tester) async {
          final renderedRequests = <frb_odl.OdlPreviewRequest>[];
          AndroidIntentPushBridge.debugOdlRendererOverride = (req) async {
            renderedRequests.add(req);
            return frb_odl.OdlPreviewResponse(
              width: req.width,
              height: req.height,
              rgba: Uint8List(req.width * req.height * 4),
              renderedElements: req.elements.length,
            );
          };
          addTearDown(() {
            AndroidIntentPushBridge.debugOdlRendererOverride = null;
          });

          final ble = _RecordingIntentPushBle(
            tags: [
              _makeTag('AA:BB:CC:DD:EE:01', 'Desk Tag'),
              _makeTag('AA:BB:CC:DD:EE:02', 'Kitchen Tag'),
            ],
          );
          final fakeImage = await tester.runAsync(() async {
            final recorder = ui.PictureRecorder();
            ui.Canvas(recorder);
            return recorder.endRecording().toImage(1, 1);
          });
          addTearDown(() => fakeImage?.dispose());

          final intake = ImageIntakeController(
            driver: const NoopImageIntakeDriver(),
          );
          final lastSentStore = LastSentPreviewStore.forWeb(
            kvStore: InMemoryWebBlobKvStore(),
            imageDecoder: (_, _, _, onDecoded) => onDecoded(fakeImage!.clone()),
          );
          final config = StudioPlatformConfig.forPlatform(
            StudioRuntimePlatform.android,
            androidMirrorAvailable: false,
            autoDiscoverOnBoot: false,
            enableForegroundMirrorScheduler: false,
          );

          await tester.pumpWidget(
            OpenDisplayStudioApp(
              platformConfig: config,
              bridge: _StubStudioBridge(),
              bleController: ble,
              intakeController: intake,
              lastSentPreviewStore: lastSentStore,
              autoDiscoverOnBoot: false,
            ),
          );
          await tester.pumpAndSettle();

          // 1. ACTION_PUSH_IMAGE targeting Kitchen Tag by friendly name.
          final png = _validPngBytes(seed: 42);
          final imgReply = await _invokeIntentPushChannel(tester, 'pushImage', {
            'image_bytes': png,
            'device_id': 'Kitchen Tag',
            'dither_preset': 'atkinson',
            'refresh_mode': 'fast',
            'source': 'intent',
          });
          await tester.pumpAndSettle();

          expect(imgReply, {'ok': true, 'status': 'sent'});
          expect(ble.uploadCalls.length, 1);
          expect(ble.uploadCalls.last.deviceKeyOverride, 'AA:BB:CC:DD:EE:02');
          expect(ble.uploadCalls.last.encodedImage, png);
          expect(ble.uploadCalls.last.algorithm, 'atkinson');
          expect(ble.uploadCalls.last.refreshMode, 'fast');
          expect(ble.uploadCalls.last.trigger, 'android_intent');

          // 2. ACTION_PUSH_ODL targeting Desk Tag explicitly (never implicit selectedTag).
          final odlReply = await _invokeIntentPushChannel(tester, 'pushOdl', {
            'odl_json': _sampleOdlJson(text: 'Status OK'),
            'device_id': 'Desk Tag',
            'refresh_mode': 'partial',
            'source': 'intent',
          });
          await tester.pumpAndSettle();

          expect(odlReply, {'ok': true, 'status': 'sent'});
          expect(renderedRequests.length, 1);
          expect(ble.uploadCalls.length, 2);
          expect(ble.uploadCalls.last.deviceKeyOverride, 'AA:BB:CC:DD:EE:01');
          expect(ble.uploadCalls.last.rgba, isNotNull);
          expect(ble.uploadCalls.last.refreshMode, 'partial');
          expect(ble.uploadCalls.last.trigger, 'android_intent');

          // 2b. Omitting device_id MUST fail closed with missing_device_id even
          // when _ble.selectedTag is set.
          final implicitTargetReply = await _invokeIntentPushChannel(
            tester,
            'pushOdl',
            {
              'odl_json': _sampleOdlJson(text: 'Should reject'),
              'refresh_mode': 'partial',
              'source': 'intent',
            },
          ) as Map;
          expect(implicitTargetReply['ok'], isFalse);
          expect(implicitTargetReply['status'], 'missing_device_id');
          expect(ble.uploadCalls.length, 2);

          // 3. Tasker FIRE_SETTING bundle for image and ODL.
          final taskerImgReply = await _invokeIntentPushChannel(
            tester,
            'fireSetting',
            {
              'action_type': 'image',
              'image_bytes': _validJpegBytes(seed: 9),
              'device_id': 'AA:BB:CC:DD:EE:02',
              'dither_preset': 'ordered',
              'refresh_mode': 'full',
            },
          );
          expect(taskerImgReply, {'ok': true, 'status': 'sent'});
          expect(ble.uploadCalls.length, 3);
          expect(ble.uploadCalls.last.trigger, 'tasker_plugin');
          expect(ble.uploadCalls.last.algorithm, 'ordered');

          final taskerOdlReply = await _invokeIntentPushChannel(
            tester,
            'fireSetting',
            {
              'action_type': 'odl',
              'odl_json': _sampleOdlJson(text: 'Tasker ODL'),
              'device_id': 'AA:BB:CC:DD:EE:01',
              'refresh_mode': 'fast',
            },
          );
          expect(taskerOdlReply, {'ok': true, 'status': 'sent'});
          expect(renderedRequests.length, 2);
          expect(ble.uploadCalls.length, 4);
          expect(ble.uploadCalls.last.trigger, 'tasker_plugin');
          expect(ble.uploadCalls.last.refreshMode, 'fast');

          // 4. Reject malformed, oversized, and unknown-device payloads before
          // any renderer or device I/O runs.
          final badMagicReply = await _invokeIntentPushChannel(
            tester,
            'pushImage',
            {
              'device_id': 'AA:BB:CC:DD:EE:01',
              'image_bytes': Uint8List.fromList([0x00, 0x11, 0x22, 0x33]),
            },
          ) as Map;
          expect(badMagicReply['ok'], isFalse);
          expect(badMagicReply['status'], 'invalid_image_format');

          final oversizedOdlReply = await _invokeIntentPushChannel(
            tester,
            'pushOdl',
            {
              'device_id': 'AA:BB:CC:DD:EE:01',
              'odl_json': jsonEncode({
                'elements': [
                  {
                    'type': 'text',
                    'x': 0,
                    'y': 0,
                    'value': 'z' * (kAndroidPushMaxOdlJsonBytes + 10),
                  },
                ],
              }),
            },
          ) as Map;
          expect(oversizedOdlReply['ok'], isFalse);
          expect(oversizedOdlReply['status'], 'payload_too_large');

          final missingDeviceReply = await _invokeIntentPushChannel(
            tester,
            'pushImage',
            {'image_bytes': _validPngBytes(), 'device_id': 'NO-SUCH-DISPLAY'},
          ) as Map;
          expect(missingDeviceReply['ok'], isFalse);
          expect(missingDeviceReply['status'], 'device_not_found');

          // Zero additional device or renderer calls from rejected requests.
          expect(ble.uploadCalls.length, 4);
          expect(renderedRequests.length, 2);

          // 5. Teardown unregisters the MethodChannel handler cleanly.
          await tester.pumpWidget(const SizedBox.shrink());
          await tester.pumpAndSettle();

          final afterDisposeReply = await _invokeIntentPushChannel(
            tester,
            'pushImage',
            {'image_bytes': _validPngBytes()},
          );
          expect(afterDisposeReply, isNull);
          expect(ble.uploadCalls.length, 4);

          ble.dispose();
          intake.dispose();
          lastSentStore.dispose();
        },
      );
    },
  );
}
