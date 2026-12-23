// ignore_for_file: deprecated_member_use
import 'dart:async';
import 'dart:typed_data';
import 'dart:ui' as ui;

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:opendisplay_studio/src/rust/api.dart' as frb;
import 'package:opendisplay_studio/src/studio/radial_rotation_dial.dart';
import 'package:opendisplay_studio/src/studio/smart_crop_bridge.dart';
import 'package:opendisplay_studio/src/studio/smart_crop_controller.dart';
import 'package:opendisplay_studio/src/studio/smart_crop_models.dart';
import 'package:opendisplay_studio/src/studio/smart_crop_viewport.dart';
import 'package:opendisplay_studio/src/theme/studio_theme.dart';

import 'support/rust_mirror_store_test_helper.dart';

/// Deterministic synthetic RGBA8888 fixture with a light neutral canvas and a
/// high-contrast red/black checkerboard subject at `(bx, by, bw, bh)`.
Uint8List _makeSubjectRgba(int w, int h, int bx, int by, int bw, int bh) {
  final rgba = Uint8List(w * h * 4);
  for (var i = 0; i < rgba.length; i += 4) {
    rgba[i] = 240;
    rgba[i + 1] = 240;
    rgba[i + 2] = 240;
    rgba[i + 3] = 255;
  }
  for (var y = by; y < (by + bh).clamp(0, h); y++) {
    for (var x = bx; x < (bx + bw).clamp(0, w); x++) {
      final idx = (y * w + x) * 4;
      if (((x + y) & 1) == 0) {
        rgba[idx] = 200;
        rgba[idx + 1] = 20;
        rgba[idx + 2] = 20;
      } else {
        rgba[idx] = 10;
        rgba[idx + 1] = 10;
        rgba[idx + 2] = 10;
      }
      rgba[idx + 3] = 255;
    }
  }
  return rgba;
}

/// Deterministic fake Rust preview renderer that quantizes RGBA to B/W/R
/// canonical pixels and echoes exact dimensions + content-derived fingerprint.
Future<frb.PreviewResponse> _fakeDitherPreview(frb.PreviewRequest req) async {
  final pixelCount = req.width * req.height;
  expect(req.rgba.length, pixelCount * 4);
  final canonical = Uint8List(pixelCount);
  final preview = Uint8List(pixelCount * 4);
  var hashAcc = req.width * 31 + req.height * 17 + req.colorSchemeWire;
  for (var i = 0; i < pixelCount; i++) {
    final r = req.rgba[i * 4];
    final g = req.rgba[i * 4 + 1];
    final b = req.rgba[i * 4 + 2];
    final int idx;
    if (r > 150 && g < 80 && b < 80) {
      idx = 2; // red
      preview[i * 4] = 190;
      preview[i * 4 + 1] = 35;
      preview[i * 4 + 2] = 30;
    } else if ((r + g + b) < 380) {
      idx = 0; // black
      preview[i * 4] = 20;
      preview[i * 4 + 1] = 20;
      preview[i * 4 + 2] = 20;
    } else {
      idx = 1; // white
      preview[i * 4] = 245;
      preview[i * 4 + 1] = 242;
      preview[i * 4 + 2] = 235;
    }
    preview[i * 4 + 3] = 255;
    canonical[i] = idx;
    hashAcc = (hashAcc * 33 + idx) & 0x7fffffff;
  }
  return frb.PreviewResponse(
    generation: req.generation,
    width: req.width,
    height: req.height,
    colorSchemeWire: req.colorSchemeWire,
    paletteId: req.paletteName ?? 'fake_palette',
    previewRgba: preview,
    canonicalPixels: canonical,
    fingerprintHex: hashAcc.toRadixString(16).padLeft(8, '0'),
  );
}

void _noopImageDecoder(
  Uint8List pixels,
  int width,
  int height,
  void Function(ui.Image image) onDecoded,
) {
  // Intentionally skip GPU texture allocation in headless unit tests.
}

const _device42Bwr = SmartCropTargetDevice(
  deviceId: 'tag-42-bwr',
  displayName: 'Living Room Tag',
  panelWidth: 400,
  panelHeight: 300,
  colorSchemeWire: 1,
  supportsPipe: true,
);

const _device73Spectra = SmartCropTargetDevice(
  deviceId: 'tag-73-spectra',
  displayName: 'Kitchen Fridge Tag',
  panelWidth: 800,
  panelHeight: 480,
  colorSchemeWire: 4,
  supportsPipe: true,
);

const _device29Legacy = SmartCropTargetDevice(
  deviceId: 'tag-29-mono',
  displayName: 'Entryway Key Tag',
  panelWidth: 296,
  panelHeight: 128,
  colorSchemeWire: 0,
  supportsPipe: false,
);

void main() {
  setUpAll(() async {
    await ensureTestRustLib();
  });

  group('OD-56 Rust SmartCropBridge & SmartCropController framing', () {
    test(
      'portrait, wide, rotated (EXIF + radial), and low-res inputs return exact panel dimensions',
      () async {
        final ctrl = SmartCropController(
          initialDevice: _device42Bwr,
          renderRgba: _fakeDitherPreview,
          imageDecoder: _noopImageDecoder,
        );
        addTearDown(ctrl.dispose);

        // 1. Portrait (120x240) with top subject -> saliency selects top crop, exact 400x300.
        final portrait = _makeSubjectRgba(120, 240, 15, 10, 90, 75);
        await ctrl.loadSourceRgba(width: 120, height: 240, rgba: portrait);
        expect(ctrl.renderedFrame, isNotNull);
        expect(ctrl.renderedFrame!.width, 400);
        expect(ctrl.renderedFrame!.height, 300);
        expect(ctrl.renderedFrame!.croppedRgba.length, 400 * 300 * 4);
        expect(ctrl.renderedFrame!.previewRgba.length, 400 * 300 * 4);
        expect(ctrl.renderedFrame!.canonicalPixels.length, 400 * 300);
        expect(
          ctrl.transform.cropRect.y,
          lessThan(0.20),
          reason: 'Saliency should bias toward the top subject in portrait photo',
        );

        // 2. Wide panorama (320x80) with far-right subject -> saliency frames right, exact 400x300.
        final wide = _makeSubjectRgba(320, 80, 230, 10, 75, 60);
        await ctrl.loadSourceRgba(width: 320, height: 80, rgba: wide);
        expect(ctrl.renderedFrame!.width, 400);
        expect(ctrl.renderedFrame!.height, 300);
        expect(ctrl.renderedFrame!.croppedRgba.length, 400 * 300 * 4);
        expect(
          ctrl.transform.cropRect.x,
          greaterThan(0.50),
          reason: 'Saliency should bias toward the right subject in wide photo',
        );

        // 3. Rotated input: EXIF Orientation=6 (90 deg CW) + radial -37.5 deg + flip H/V.
        await ctrl.loadSourceRgba(
          width: 120,
          height: 60,
          rgba: _makeSubjectRgba(120, 60, 10, 10, 40, 40),
          exifOrientation: 6,
        );
        expect(ctrl.orientedWidth, 60);
        expect(ctrl.orientedHeight, 120);
        await ctrl.setRotationDeg(-37.5);
        await ctrl.toggleFlipHorizontal();
        await ctrl.toggleFlipVertical();
        expect(ctrl.renderedFrame!.width, 400);
        expect(ctrl.renderedFrame!.height, 300);
        expect(ctrl.renderedFrame!.canonicalPixels.length, 400 * 300);

        // 4. Low-resolution input (16x12) upscaled cleanly to exact 400x300.
        await ctrl.straighten();
        await ctrl.loadSourceRgba(
          width: 16,
          height: 12,
          rgba: _makeSubjectRgba(16, 12, 4, 3, 8, 6),
        );
        expect(ctrl.renderedFrame!.width, 400);
        expect(ctrl.renderedFrame!.height, 300);
        expect(ctrl.renderedFrame!.croppedRgba.length, 400 * 300 * 4);
        expect(ctrl.renderedFrame!.canonicalPixels.length, 400 * 300);
      },
    );

    test(
      'device switch keeps exact pixel dimensions, crop aspect, and preview in sync',
      () async {
        final ctrl = SmartCropController(
          initialDevice: _device42Bwr,
          renderRgba: _fakeDitherPreview,
          imageDecoder: _noopImageDecoder,
        );
        addTearDown(ctrl.dispose);

        await ctrl.loadSourceRgba(
          width: 200,
          height: 200,
          rgba: _makeSubjectRgba(200, 200, 40, 40, 120, 120),
        );
        expect(ctrl.renderedFrame!.deviceId, _device42Bwr.deviceId);
        expect(ctrl.renderedFrame!.width, 400);
        expect(ctrl.renderedFrame!.height, 300);

        // Switch to 800x480 Spectra 6 panel.
        await ctrl.setTargetDevice(_device73Spectra);
        expect(ctrl.renderedFrame!.deviceId, _device73Spectra.deviceId);
        expect(ctrl.renderedFrame!.width, 800);
        expect(ctrl.renderedFrame!.height, 480);
        expect(ctrl.renderedFrame!.croppedRgba.length, 800 * 480 * 4);
        expect(ctrl.renderedFrame!.canonicalPixels.length, 800 * 480);
        final cropRatio73 =
            ctrl.transform.cropRect.width / ctrl.transform.cropRect.height;
        expect(cropRatio73, closeTo(800 / 480, 0.05));

        // Switch to 296x128 wide narrow panel.
        await ctrl.setTargetDevice(_device29Legacy);
        expect(ctrl.renderedFrame!.deviceId, _device29Legacy.deviceId);
        expect(ctrl.renderedFrame!.width, 296);
        expect(ctrl.renderedFrame!.height, 128);
        expect(ctrl.renderedFrame!.croppedRgba.length, 296 * 128 * 4);
      },
    );

    test(
      'EXIF orientation=6 rotates source before canonical palette conversion',
      () async {
        // 4x2 image: top row black, bottom row white.
        final src = Uint8List(4 * 2 * 4);
        for (var y = 0; y < 2; y++) {
          for (var x = 0; x < 4; x++) {
            final idx = (y * 4 + x) * 4;
            final c = y == 0 ? 0 : 255;
            src[idx] = c;
            src[idx + 1] = c;
            src[idx + 2] = c;
            src[idx + 3] = 255;
          }
        }
        final oriented = await const RustSmartCropBridge().prepareOrientedSource(
          srcWidth: 4,
          srcHeight: 2,
          srcRgba: src,
          exifOrientation: 6,
        );
        expect(oriented.width, 2);
        expect(oriented.height, 4);
        // (0,0) should now be white (255), (1,0) should be black (0).
        expect(oriented.rgba[0], 255);
        expect(oriented.rgba[4], 0);
      },
    );
  });

  group('OD-56 SmartCropStudioPanel UI & upward flick-to-send', () {
    testWidgets(
      'upward flick-to-send routes exact previewed pixels to Pipe queue and surfaces progress',
      (tester) async {
        SmartCropUploadPayload? capturedPayload;
        final sendCompleter = Completer<SmartCropUploadOutcome>();

        final ctrl = SmartCropController(
          initialDevice: _device42Bwr,
          renderRgba: _fakeDitherPreview,
          imageDecoder: _noopImageDecoder,
          onSend: (payload, onProgress) async {
            capturedPayload = payload;
            onProgress(
              const SmartCropTransferProgress(
                stage: SmartCropTransferStage.sending,
                fraction: 0.45,
                message: 'Transferring via Pipe (45%)…',
              ),
            );
            return sendCompleter.future;
          },
        );
        addTearDown(ctrl.dispose);

        await tester.runAsync(
          () => ctrl.loadSourceRgba(
            width: 160,
            height: 120,
            rgba: _makeSubjectRgba(160, 120, 30, 20, 80, 60),
          ),
        );
        final previewedFrame = ctrl.renderedFrame!;

        await tester.pumpWidget(
          MaterialApp(
            theme: buildStudioTheme(),
            home: Scaffold(
              body: SingleChildScrollView(
                child: SmartCropStudioPanel(controller: ctrl),
              ),
            ),
          ),
        );
        await tester.pump();

        expect(find.text('Living Room Tag · 400×300 px'), findsOneWidget);
        expect(find.byType(RadialRotationDial), findsOneWidget);

        // Perform an upward flick gesture on the flick-to-send zone.
        await tester.fling(
          find.byKey(const ValueKey('flick_to_send_gesture_zone')),
          const Offset(0, -120),
          900,
        );
        await tester.pump();

        // Exact same cropped & dithered pixels were routed through the queue.
        expect(capturedPayload, isNotNull);
        expect(capturedPayload!.preferPipe, isTrue);
        expect(capturedPayload!.frame.width, previewedFrame.width);
        expect(capturedPayload!.frame.height, previewedFrame.height);
        expect(
          capturedPayload!.frame.croppedRgba,
          orderedEquals(previewedFrame.croppedRgba),
        );
        expect(
          capturedPayload!.frame.previewRgba,
          orderedEquals(previewedFrame.previewRgba),
        );
        expect(
          capturedPayload!.frame.canonicalPixels,
          orderedEquals(previewedFrame.canonicalPixels),
        );
        expect(
          capturedPayload!.frame.fingerprintHex,
          previewedFrame.fingerprintHex,
        );

        // Live progress bar is visible while in flight.
        expect(
          find.byKey(const ValueKey('flick_send_progress_bar')),
          findsOneWidget,
        );

        // Complete the transfer and verify completion status.
        sendCompleter.complete(
          const SmartCropUploadOutcome(
            usedPipe: true,
            summaryMessage: 'Sent via Pipe (400×300)',
          ),
        );
        await tester.pumpAndSettle();
        expect(
          find.byKey(const ValueKey('flick_send_completed_status')),
          findsOneWidget,
        );
        expect(find.text('Sent via Pipe (400×300)'), findsOneWidget);
      },
    );

    testWidgets(
      'surfaces Pipe downgrade notice on non-Pipe panel and upload errors cleanly',
      (tester) async {
        var shouldFail = false;
        SmartCropUploadPayload? lastPayload;

        final ctrl = SmartCropController(
          initialDevice: _device29Legacy,
          renderRgba: _fakeDitherPreview,
          imageDecoder: _noopImageDecoder,
          onSend: (payload, onProgress) async {
            lastPayload = payload;
            if (shouldFail) {
              throw StateError('BLE link lost mid-frame');
            }
            return const SmartCropUploadOutcome(usedPipe: false);
          },
        );
        addTearDown(ctrl.dispose);

        await tester.runAsync(
          () => ctrl.loadSourceRgba(
            width: 100,
            height: 80,
            rgba: _makeSubjectRgba(100, 80, 10, 10, 50, 50),
          ),
        );

        await tester.pumpWidget(
          MaterialApp(
            theme: buildStudioTheme(),
            home: Scaffold(
              body: SingleChildScrollView(
                child: SmartCropStudioPanel(controller: ctrl),
              ),
            ),
          ),
        );
        await tester.pump();

        // Upward flick on non-Pipe panel downgrades cleanly and shows banner.
        await tester.fling(
          find.byKey(const ValueKey('flick_to_send_gesture_zone')),
          const Offset(0, -100),
          800,
        );
        await tester.pumpAndSettle();

        expect(lastPayload, isNotNull);
        expect(lastPayload!.preferPipe, isFalse);
        expect(
          find.byKey(const ValueKey('flick_send_downgrade_banner')),
          findsOneWidget,
        );

        // Trigger a failing upload and verify error surfacing.
        shouldFail = true;
        await tester.fling(
          find.byKey(const ValueKey('flick_to_send_gesture_zone')),
          const Offset(0, -100),
          800,
        );
        await tester.pumpAndSettle();

        expect(
          find.byKey(const ValueKey('flick_send_error_text')),
          findsOneWidget,
        );
        expect(find.textContaining('BLE link lost mid-frame'), findsOneWidget);
      },
    );

    testWidgets(
      'desktop and mobile controls update rotation, straighten, flip H/V, and aspect preset',
      (tester) async {
        final ctrl = SmartCropController(
          initialDevice: _device42Bwr,
          renderRgba: _fakeDitherPreview,
          imageDecoder: _noopImageDecoder,
        );
        addTearDown(ctrl.dispose);

        await tester.runAsync(
          () => ctrl.loadSourceRgba(
            width: 160,
            height: 120,
            rgba: _makeSubjectRgba(160, 120, 20, 20, 60, 60),
          ),
        );

        // Desktop layout (>= 768px) shows Rotate 90 CCW/CW, 180, Straighten.
        tester.view.physicalSize = const Size(1000, 800);
        tester.view.devicePixelRatio = 1.0;
        addTearDown(tester.view.reset);

        await tester.pumpWidget(
          MaterialApp(
            theme: buildStudioTheme(),
            home: Scaffold(
              body: SingleChildScrollView(
                child: SmartCropStudioPanel(controller: ctrl),
              ),
            ),
          ),
        );
        await tester.pump();

        await tester.tap(find.byKey(const ValueKey('btn_rotate_90_cw')));
        await tester.pump();
        expect(ctrl.transform.rotationDeg, 90.0);

        await tester.tap(find.byKey(const ValueKey('btn_straighten')));
        await tester.pump();
        expect(ctrl.transform.rotationDeg, 0.0);

        await tester.tap(find.byKey(const ValueKey('crop_bar_flip_h')));
        await tester.pump();
        expect(ctrl.transform.flipHorizontal, isTrue);

        await tester.tap(find.byKey(const ValueKey('crop_bar_flip_v')));
        await tester.pump();
        expect(ctrl.transform.flipVertical, isTrue);

        await tester.tap(find.byKey(const ValueKey('crop_bar_panel_aspect')));
        await tester.pump();
        expect(ctrl.transform.aspectPreset, SmartCropAspectPreset.ratio4x3);
      },
    );
  });
}
