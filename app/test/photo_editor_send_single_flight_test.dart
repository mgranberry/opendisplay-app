// ignore_for_file: deprecated_member_use
import 'dart:async';
import 'dart:typed_data';
import 'dart:ui' as ui;

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:opendisplay_studio/src/ble/universal_ble_adapter.dart';
import 'package:opendisplay_studio/src/editor/photo_editor_controller.dart';
import 'package:opendisplay_studio/src/editor/photo_editor_screen.dart';
import 'package:opendisplay_studio/src/intake/image_intake.dart';
import 'package:opendisplay_studio/src/rust/api.dart' as frb;
import 'package:opendisplay_studio/src/rust/ble.dart' as frb_ble;

class _RecordingSendBleController extends BleBridgeController {
  _RecordingSendBleController()
    : super(driver: UniversalBlePlatformDriver(), simulated: true);

  final List<Map<String, Object?>> sendCalls = [];

  @override
  bool canSendDirectRgba(
    String deviceKey, {
    required int width,
    required int height,
  }) => false;

  @override
  Future<frb_ble.TransferSessionReport?> sendTestPattern({
    String? deviceKeyOverride,
    String refreshMode = 'full',
    String algorithm = 'atkinson',
    int colorSchemeWire = 0,
    int? driveMode,
    Uint8List? encodedImage,
    int rotationDeg = 0,
    String fitMode = 'cover',
    double contrast = 1.0,
    double exposure = 1.0,
    double saturation = 1.0,
    double toneMapKnee = 0.0,
    bool autoContrast = true,
    double? gamma,
    double? shadowBoost,
    double? highlightCompress,
    double? vibrance,
    double? sharpen,
    int? mattePx,
    String trigger = 'manual',
  }) async {
    sendCalls.add({
      'deviceKey': deviceKeyOverride,
      'algorithm': algorithm,
      'contrast': contrast,
      'exposure': exposure,
      'saturation': saturation,
      'autoContrast': autoContrast,
      'gamma': gamma,
      'shadowBoost': shadowBoost,
      'highlightCompress': highlightCompress,
      'sharpen': sharpen,
      'mattePx': mattePx,
      'rotationDeg': rotationDeg,
      'fitMode': fitMode,
      'trigger': trigger,
      'encodedBytesLen': encodedImage?.length,
    });
    return frb_ble.TransferSessionReport(
      jobId: BigInt.one,
      connectionId: BigInt.one,
      deviceKey: deviceKeyOverride ?? 'lan:192.168.1.50:2446',
      simulated: true,
      outcome: 'completed',
      configReadOk: true,
      panelWidth: 4,
      panelHeight: 4,
      colorSchemeWire: colorSchemeWire,
      compressedUpload: false,
      rawBytes: BigInt.from(encodedImage?.length ?? 0),
      encodedBytes: BigInt.from(encodedImage?.length ?? 0),
      writes: BigInt.one,
      retransmissions: BigInt.zero,
      maxWriteValue: 244,
      maxWriteNrValue: 244,
      transferUs: BigInt.from(1000),
      refreshUs: BigInt.from(1000),
      e2EUs: BigInt.from(2000),
      error: null,
    );
  }
}

void _fakeRgbaDecoder(
  Uint8List pixels,
  int width,
  int height,
  void Function(ui.Image image) onDecoded,
) {
  final recorder = ui.PictureRecorder();
  final canvas = ui.Canvas(recorder);
  canvas.drawRect(
    ui.Rect.fromLTWH(0, 0, width.toDouble(), height.toDouble()),
    ui.Paint(),
  );
  final picture = recorder.endRecording();
  unawaited(
    picture.toImage(width, height).then((img) {
      picture.dispose();
      onDecoded(img);
    }),
  );
}

frb.PreviewResponse _fakePreviewResponse(
  BigInt generation,
  int width,
  int height,
) {
  final rgba = Uint8List(width * height * 4);
  return frb.PreviewResponse(
    generation: generation,
    width: width,
    height: height,
    colorSchemeWire: 4,
    canonicalPixels: Uint8List(width * height),
    previewRgba: rgba,
    sourceRgba: rgba,
    paletteId: 'spectra6',
    fingerprintHex: 'abc123',
    sourceHandle: null,
  );
}

void main() {
  TestWidgetsFlutterBinding.ensureInitialized();

  group('FE-1 PhotoEditorController send single-flight & immutable snapshot', () {
    test(
      'sendPreCroppedFrame latches isSending synchronously before '
      '_encodeRgbaToPng so double-tap never runs duplicate encodes/uploads',
      () async {
        final ble = _RecordingSendBleController();
        ble.addLanEndpoint(
          host: '192.168.1.50',
          port: 2446,
          name: 'Studio Frame',
        );
        await Future<void>.delayed(const Duration(milliseconds: 20));
        final intake = ImageIntakeController(
          driver: const NoopImageIntakeDriver(),
        );
        addTearDown(ble.dispose);
        addTearDown(intake.dispose);

        var encodeCalls = 0;
        final encodeGate = Completer<Uint8List?>();
        final ctrl = PhotoEditorController(
          ble: ble,
          intake: intake,
          initialDeviceKey: 'lan:192.168.1.50:2446',
          listTonePresets: () async => const [],
          renderEncoded: (req) async =>
              _fakePreviewResponse(req.generation, req.width, req.height),
          renderRgba: (req) async =>
              _fakePreviewResponse(req.generation, req.width, req.height),
          renderSmartCropEncoded: (req) async => _fakePreviewResponse(
            req.generation,
            req.targetWidth,
            req.targetHeight,
          ),
          encodeRgbaToPng: (rgba, w, h) {
            encodeCalls++;
            return encodeGate.future;
          },
          imageDecoder: _fakeRgbaDecoder,
          debounce: Duration.zero,
          enableAlgorithmThumbnails: false,
        );
        addTearDown(ctrl.dispose);
        await ctrl.initialize();

        final rgba = Uint8List(4 * 4 * 4);
        final first = ctrl.sendPreCroppedFrame(
          width: 4,
          height: 4,
          croppedRgba: rgba,
          previewRgba: rgba,
          fingerprintHex: 'fp1',
        );

        // Synchronously busy BEFORE encode completes!
        expect(ctrl.isSending, isTrue);
        expect(ctrl.isPreparingSend, isTrue);

        // Rapid double-tap must be rejected immediately.
        final second = await ctrl.sendPreCroppedFrame(
          width: 4,
          height: 4,
          croppedRgba: rgba,
          previewRgba: rgba,
          fingerprintHex: 'fp2',
        );
        expect(second, isNull);
        expect(encodeCalls, 1);

        encodeGate.complete(Uint8List.fromList([1, 2, 3, 4]));
        final report = await first;
        expect(report?.outcome, 'completed');
        expect(ble.sendCalls, hasLength(1));
        expect(ctrl.isSending, isFalse);
        expect(ctrl.isPreparingSend, isFalse);
      },
    );

    test(
      'send() captures immutable snapshot before _encodeRgbaToPng so live '
      'slider/geometry edits mid-encode never mutate the in-flight upload',
      () async {
        final ble = _RecordingSendBleController();
        ble.addLanEndpoint(
          host: '192.168.1.50',
          port: 2446,
          name: 'Studio Frame',
        );
        await Future<void>.delayed(const Duration(milliseconds: 20));
        final intake = ImageIntakeController(
          driver: const NoopImageIntakeDriver(),
        );
        addTearDown(ble.dispose);
        addTearDown(intake.dispose);

        final encodeGate = Completer<Uint8List?>();
        final ctrl = PhotoEditorController(
          ble: ble,
          intake: intake,
          initialDeviceKey: 'lan:192.168.1.50:2446',
          listTonePresets: () async => const [],
          renderEncoded: (req) async =>
              _fakePreviewResponse(req.generation, 4, 4),
          renderRgba: (req) async => _fakePreviewResponse(req.generation, 4, 4),
          renderSmartCropEncoded: (req) async =>
              _fakePreviewResponse(req.generation, 4, 4),
          encodeRgbaToPng: (rgba, w, h) => encodeGate.future,
          imageDecoder: _fakeRgbaDecoder,
          debounce: Duration.zero,
          enableAlgorithmThumbnails: false,
        );
        addTearDown(ctrl.dispose);
        await ctrl.initialize();
        await ctrl.setEncodedPhoto(Uint8List.fromList([9, 9, 9]));
        // Enable custom geometry so send() goes through _encodeRgbaToPng.
        await ctrl.setGeometry(flipHorizontal: true, immediate: true);
        await ctrl.setTone(
          contrast: 1.25,
          exposure: 1.15,
          sharpen: 0.4,
          immediate: true,
        );
        await ctrl.setMattePx(8, immediate: true);

        expect(ctrl.isPreviewCurrent, isTrue);
        final sendFuture = ctrl.send();
        expect(ctrl.isSending, isTrue);
        expect(ctrl.isPreparingSend, isTrue);

        // Mutate live parameters while _encodeRgbaToPng is still pending!
        unawaited(
          ctrl.setTone(
            contrast: 0.5,
            exposure: 0.6,
            sharpen: 0.0,
            immediate: true,
          ),
        );
        unawaited(ctrl.setMattePx(24, immediate: true));

        encodeGate.complete(Uint8List.fromList([0x89, 0x50, 0x4E, 0x47]));
        expect(await sendFuture, isTrue);

        expect(ble.sendCalls, hasLength(1));
        final sent = ble.sendCalls.single;
        expect(sent['contrast'], 1.25);
        expect(sent['exposure'], 1.15);
        expect(sent['sharpen'], 0.4);
        expect(sent['mattePx'], 8);
      },
    );

    test(
      'cancelSendPreparation() aborts cleanly before admitting to _ble',
      () async {
        final ble = _RecordingSendBleController();
        ble.addLanEndpoint(
          host: '192.168.1.50',
          port: 2446,
          name: 'Studio Frame',
        );
        await Future<void>.delayed(const Duration(milliseconds: 20));
        final intake = ImageIntakeController(
          driver: const NoopImageIntakeDriver(),
        );
        addTearDown(ble.dispose);
        addTearDown(intake.dispose);

        final encodeGate = Completer<Uint8List?>();
        final ctrl = PhotoEditorController(
          ble: ble,
          intake: intake,
          initialDeviceKey: 'lan:192.168.1.50:2446',
          listTonePresets: () async => const [],
          renderEncoded: (req) async =>
              _fakePreviewResponse(req.generation, 4, 4),
          renderRgba: (req) async => _fakePreviewResponse(req.generation, 4, 4),
          renderSmartCropEncoded: (req) async =>
              _fakePreviewResponse(req.generation, 4, 4),
          encodeRgbaToPng: (rgba, w, h) => encodeGate.future,
          imageDecoder: _fakeRgbaDecoder,
          debounce: Duration.zero,
          enableAlgorithmThumbnails: false,
        );
        addTearDown(ctrl.dispose);
        await ctrl.initialize();
        await ctrl.setEncodedPhoto(Uint8List.fromList([9, 9, 9]));
        await ctrl.setGeometry(flipHorizontal: true, immediate: true);

        final sendFuture = ctrl.send();
        expect(ctrl.isPreparingSend, isTrue);

        ctrl.cancelSendPreparation();
        encodeGate.complete(Uint8List.fromList([1, 2, 3]));
        expect(await sendFuture, isFalse);

        // Transport was never admitted!
        expect(ble.sendCalls, isEmpty);
        expect(ctrl.isSending, isFalse);
        expect(ctrl.isPreparingSend, isFalse);
        expect(ctrl.sendError, isNull);
      },
    );

    testWidgets(
      'Send CTA is disabled while render is pending or generation is stale',
      (tester) async {
        final ble = _RecordingSendBleController();
        ble.addLanEndpoint(
          host: '192.168.1.50',
          port: 2446,
          name: 'Studio Frame',
        );
        await tester.runAsync(
          () => Future<void>.delayed(const Duration(milliseconds: 20)),
        );
        final intake = ImageIntakeController(
          driver: const NoopImageIntakeDriver(),
        );
        addTearDown(ble.dispose);
        addTearDown(intake.dispose);

        Completer<frb.PreviewResponse>? renderGate;
        final ctrl = PhotoEditorController(
          ble: ble,
          intake: intake,
          initialDeviceKey: 'lan:192.168.1.50:2446',
          listTonePresets: () async => const [],
          renderEncoded: (req) async {
            final gate = renderGate;
            if (gate != null) return gate.future;
            return _fakePreviewResponse(req.generation, 4, 4);
          },
          renderRgba: (req) async {
            final gate = renderGate;
            if (gate != null) return gate.future;
            return _fakePreviewResponse(req.generation, 4, 4);
          },
          renderSmartCropEncoded: (req) async {
            final gate = renderGate;
            if (gate != null) return gate.future;
            return _fakePreviewResponse(req.generation, 4, 4);
          },
          imageDecoder: _fakeRgbaDecoder,
          debounce: Duration.zero,
          enableAlgorithmThumbnails: false,
        );
        addTearDown(ctrl.dispose);

        await tester.pumpWidget(
          MaterialApp(
            home: PhotoEditorScreen(ble: ble, intake: intake, controller: ctrl),
          ),
        );
        await tester.runAsync(
          () => ctrl.setEncodedPhoto(Uint8List.fromList([1, 2, 3])),
        );
        await tester.runAsync(
          () => ctrl.setGeometry(flipHorizontal: true, immediate: true),
        );
        await tester.pump();
        expect(ctrl.isPreviewCurrent, isTrue);
        expect(ctrl.isSendBlockedByPendingRender, isFalse);

        // Start a new render that stays in flight -> isPreviewCurrent becomes
        // false, isSendBlockedByPendingRender becomes true, and send() rejects
        // stale custom-geometry pixels!
        renderGate = Completer<frb.PreviewResponse>();
        unawaited(ctrl.setTone(contrast: 1.4, immediate: true));
        await tester.pump();

        expect(ctrl.isRendering, isTrue);
        expect(ctrl.isPreviewCurrent, isFalse);
        expect(ctrl.isSendBlockedByPendingRender, isTrue);
        expect(await ctrl.send(), isFalse);
        expect(ble.sendCalls, isEmpty);

        // Complete the render -> preview is current again.
        renderGate.complete(_fakePreviewResponse(BigInt.from(3), 4, 4));
        await tester.runAsync(() => Future<void>.delayed(Duration.zero));
        await tester.pump();
        expect(ctrl.isPreviewCurrent, isTrue);
        expect(ctrl.isSendBlockedByPendingRender, isFalse);
      },
    );
  });
}
