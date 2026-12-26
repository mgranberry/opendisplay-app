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

class _ControllableCropBridge implements SmartCropBridge {
  int prepareCalls = 0;
  int saliencyCalls = 0;
  int cropCalls = 0;
  int activeCropCalls = 0;
  int maxConcurrentCropCalls = 0;

  final List<({int srcW, int srcH, int targetW, int targetH, SmartCropRect rect})>
  cropRequests = [];
  final List<({int srcW, int srcH, double userRotDeg})> prepareRequests = [];

  final List<Completer<({int width, int height, Uint8List rgba})>>
  pendingPrepares = [];
  final List<Completer<SaliencyResult>> pendingSaliencies = [];
  final List<Completer<Uint8List>> pendingCrops = [];

  bool holdPrepares = false;
  bool holdSaliencies = false;
  bool holdCrops = false;
  bool throwOnNextCrop = false;

  @override
  SmartCropRect coverCropRect({
    required int srcWidth,
    required int srcHeight,
    required double targetRatio,
  }) => SmartCropRect.full;

  @override
  Future<({int width, int height, Uint8List rgba})> prepareOrientedSource({
    required int srcWidth,
    required int srcHeight,
    required Uint8List srcRgba,
    int exifOrientation = 1,
    int deviceRotationDeg = 0,
    bool flipHorizontal = false,
    bool flipVertical = false,
    double userRotationDeg = 0.0,
    int backgroundR = 255,
    int backgroundG = 255,
    int backgroundB = 255,
  }) async {
    prepareCalls += 1;
    prepareRequests.add((
      srcW: srcWidth,
      srcH: srcHeight,
      userRotDeg: userRotationDeg,
    ));
    if (holdPrepares) {
      final c = Completer<({int width, int height, Uint8List rgba})>();
      pendingPrepares.add(c);
      return c.future;
    }
    final swapped = (userRotationDeg.abs() - 90.0).abs() < 1e-3;
    final outW = swapped ? srcHeight : srcWidth;
    final outH = swapped ? srcWidth : srcHeight;
    return (
      width: outW,
      height: outH,
      rgba: Uint8List(outW * outH * 4),
    );
  }

  @override
  Future<SaliencyResult> analyzeSaliency({
    required int width,
    required int height,
    required Uint8List rgba,
    required double targetAspectRatio,
  }) async {
    saliencyCalls += 1;
    if (holdSaliencies) {
      final c = Completer<SaliencyResult>();
      pendingSaliencies.add(c);
      return c.future;
    }
    return const SaliencyResult(
      centerX: 0.5,
      centerY: 0.5,
      suggestedCrop: SmartCropRect(x: 0.1, y: 0.1, width: 0.8, height: 0.8),
      score: 1.0,
    );
  }

  @override
  Future<Uint8List> cropAndResizeToExactPanel({
    required int srcWidth,
    required int srcHeight,
    required Uint8List srcRgba,
    required int targetWidth,
    required int targetHeight,
    required SmartCropRect cropRect,
    required SmartCropFitMode fitMode,
    SmartCropAspectPreset aspectPreset = SmartCropAspectPreset.panel,
    bool saliencyFraming = false,
    int backgroundR = 255,
    int backgroundG = 255,
    int backgroundB = 255,
  }) async {
    cropCalls += 1;
    activeCropCalls += 1;
    if (activeCropCalls > maxConcurrentCropCalls) {
      maxConcurrentCropCalls = activeCropCalls;
    }
    cropRequests.add((
      srcW: srcWidth,
      srcH: srcHeight,
      targetW: targetWidth,
      targetH: targetHeight,
      rect: cropRect,
    ));
    try {
      if (throwOnNextCrop) {
        throwOnNextCrop = false;
        throw StateError('simulated crop failure');
      }
      if (holdCrops) {
        final c = Completer<Uint8List>();
        pendingCrops.add(c);
        return await c.future;
      }
      return Uint8List(targetWidth * targetHeight * 4);
    } finally {
      activeCropCalls -= 1;
    }
  }
}

void _noopDecoder(
  Uint8List pixels,
  int width,
  int height,
  void Function(ui.Image image) onDecoded,
) {}

const _testDevice = SmartCropTargetDevice(
  deviceId: 'test-panel',
  displayName: 'Test Panel',
  panelWidth: 80,
  panelHeight: 48,
  colorSchemeWire: 4,
);

void main() {
  test(
    'single-slot latest-wins coalescing prevents overlapping FFI calls and skips stale dithers',
    () async {
      final bridge = _ControllableCropBridge();
      var renderRgbaCalls = 0;
      final renderedGenerations = <int>[];

      final ctrl = SmartCropController(
        initialDevice: _testDevice,
        cropBridge: bridge,
        imageDecoder: _noopDecoder,
        renderRgba: (req) async {
          renderRgbaCalls += 1;
          renderedGenerations.add(req.generation.toInt());
          return frb.PreviewResponse(
            generation: req.generation,
            width: req.width,
            height: req.height,
            colorSchemeWire: req.colorSchemeWire,
            paletteId: 'test',
            previewRgba: Uint8List(req.width * req.height * 4),
            canonicalPixels: Uint8List(req.width * req.height),
            fingerprintHex: 'gen-${req.generation}',
          );
        },
      );
      addTearDown(ctrl.dispose);

      await ctrl.loadSourceRgba(
        width: 120,
        height: 80,
        rgba: Uint8List(120 * 80 * 4),
      );
      expect(bridge.cropCalls, 1);
      expect(renderRgbaCalls, 1);

      // Hold FFI crop calls and issue 5 rapid manual crop updates.
      bridge.holdCrops = true;
      bridge.cropRequests.clear();
      final f1 = ctrl.setManualCropRect(
        const SmartCropRect(x: 0.05, y: 0.05, width: 0.5, height: 0.5),
      );
      final f2 = ctrl.setManualCropRect(
        const SmartCropRect(x: 0.10, y: 0.10, width: 0.5, height: 0.5),
      );
      final f3 = ctrl.setManualCropRect(
        const SmartCropRect(x: 0.15, y: 0.15, width: 0.5, height: 0.5),
      );
      final f4 = ctrl.setManualCropRect(
        const SmartCropRect(x: 0.20, y: 0.20, width: 0.5, height: 0.5),
      );
      final latestRect = const SmartCropRect(
        x: 0.25,
        y: 0.25,
        width: 0.5,
        height: 0.5,
      );
      final f5 = ctrl.setManualCropRect(latestRect);
      await Future<void>.delayed(Duration.zero);

      // Exactly 1 in-flight crop FFI call; intermediate 2..4 coalesced.
      expect(bridge.pendingCrops.length, 1);
      expect(bridge.maxConcurrentCropCalls, 1);

      // Complete call #1 -> superseded, so renderRgba is SKIPPED for it and call #2 starts with latestRect!
      final firstCompleter = bridge.pendingCrops.removeAt(0);
      firstCompleter.complete(Uint8List(80 * 48 * 4));
      await Future<void>.delayed(Duration.zero);

      expect(renderRgbaCalls, 1, reason: 'Superseded crop must skip dither FFI');
      expect(bridge.pendingCrops.length, 1);
      expect(bridge.cropRequests.last.rect, latestRect);
      expect(bridge.maxConcurrentCropCalls, 1);

      // Complete coalesced latest crop -> dither runs once and all callers resolve.
      final latestCompleter = bridge.pendingCrops.removeAt(0);
      latestCompleter.complete(Uint8List(80 * 48 * 4));
      await Future.wait([f1, f2, f3, f4, f5]);

      expect(bridge.cropRequests.length, 2);
      expect(renderRgbaCalls, 2);
      expect(ctrl.transform.cropRect, latestRect);
      expect(ctrl.renderedFrame?.generation, ctrl.generation);
      expect(ctrl.previewBusy, isFalse);
    },
  );

  test(
    'pre-await generation guards reject out-of-order oriented source and stale saliency',
    () async {
      final bridge = _ControllableCropBridge();
      final ctrl = SmartCropController(
        initialDevice: _testDevice,
        cropBridge: bridge,
        imageDecoder: _noopDecoder,
        renderRgba: (req) async => frb.PreviewResponse(
          generation: req.generation,
          width: req.width,
          height: req.height,
          colorSchemeWire: req.colorSchemeWire,
          paletteId: 'test',
          previewRgba: Uint8List(req.width * req.height * 4),
          canonicalPixels: Uint8List(req.width * req.height),
          fingerprintHex: 'ok',
        ),
      );
      addTearDown(ctrl.dispose);

      await ctrl.loadSourceRgba(
        width: 100,
        height: 80,
        rgba: Uint8List(100 * 80 * 4),
      );

      // 1) Out-of-order prepareOrientedSource: rot 15 finishes AFTER rot 45 -> 45 wins!
      bridge.holdPrepares = true;
      final rot15 = ctrl.setRotationDeg(15.0);
      final rot45 = ctrl.setRotationDeg(45.0);
      await Future<void>.delayed(Duration.zero);
      expect(bridge.pendingPrepares.length, 2);

      // Complete newer (45 deg) first with 90x70 dimensions.
      bridge.pendingPrepares[1].complete((
        width: 90,
        height: 70,
        rgba: Uint8List(90 * 70 * 4),
      ));
      await rot45;
      expect(ctrl.orientedWidth, 90);
      expect(ctrl.orientedHeight, 70);

      // Now complete stale older (15 deg) with 55x55 -> MUST be ignored!
      bridge.pendingPrepares[0].complete((
        width: 55,
        height: 55,
        rgba: Uint8List(55 * 55 * 4),
      ));
      await rot15;
      expect(ctrl.orientedWidth, 90);
      expect(ctrl.orientedHeight, 70);

      // 2) Stale analyzeSaliency finishing after setManualCropRect must NOT overwrite manual crop.
      bridge.holdPrepares = false;
      bridge.holdSaliencies = true;
      final autoFuture = ctrl.applySmartSaliencyCrop();
      await Future<void>.delayed(Duration.zero);
      expect(bridge.pendingSaliencies.length, 1);

      const userRect = SmartCropRect(x: 0.3, y: 0.2, width: 0.4, height: 0.4);
      await ctrl.setManualCropRect(userRect);

      bridge.pendingSaliencies.removeAt(0).complete(
        const SaliencyResult(
          centerX: 0.1,
          centerY: 0.1,
          suggestedCrop: SmartCropRect(x: 0.0, y: 0.0, width: 0.5, height: 0.5),
          score: 0.9,
        ),
      );
      await autoFuture;
      expect(ctrl.transform.cropRect, userRect);
      expect(ctrl.transform.isManualCrop, isTrue);
    },
  );

  test(
    'downscaled editing proxy shrinks oversized source once and live GPU rotation skips FFI until commit',
    () async {
      final bridge = _ControllableCropBridge();
      final ctrl = SmartCropController(
        initialDevice: _testDevice,
        cropBridge: bridge,
        imageDecoder: _noopDecoder,
        editingProxyMaxEdge: 120,
        renderRgba: (req) async => frb.PreviewResponse(
          generation: req.generation,
          width: req.width,
          height: req.height,
          colorSchemeWire: req.colorSchemeWire,
          paletteId: 'test',
          previewRgba: Uint8List(req.width * req.height * 4),
          canonicalPixels: Uint8List(req.width * req.height),
          fingerprintHex: 'proxy',
        ),
      );
      addTearDown(ctrl.dispose);

      // Oversized 400x300 source downscales once to 120x90 editing proxy.
      await ctrl.loadSourceRgba(
        width: 400,
        height: 300,
        rgba: Uint8List(400 * 300 * 4),
      );
      expect(ctrl.rawWidth, 400);
      expect(ctrl.rawHeight, 300);
      expect(ctrl.editingProxyWidth, 120);
      expect(ctrl.editingProxyHeight, 90);
      expect(bridge.prepareRequests.last.srcW, 120);
      expect(bridge.prepareRequests.last.srcH, 90);

      // Live dial drag calls setDraftRotationDeg: ZERO FFI calls!
      final preparesBefore = bridge.prepareCalls;
      final cropsBefore = bridge.cropCalls;
      ctrl.setDraftRotationDeg(12.5);
      ctrl.setDraftRotationDeg(24.0);
      ctrl.setDraftRotationDeg(31.5);
      expect(ctrl.displayRotationDeg, closeTo(31.5, 1e-6));
      expect(ctrl.pendingRotationDeltaDeg, closeTo(31.5, 1e-6));
      expect(bridge.prepareCalls, preparesBefore);
      expect(bridge.cropCalls, cropsBefore);

      // Commit on pointer release: 1 Rust orient call, pending delta returns to 0.
      await ctrl.commitDraftRotationDeg();
      expect(bridge.prepareCalls, preparesBefore + 1);
      expect(ctrl.transform.rotationDeg, closeTo(31.5, 1e-6));
      expect(ctrl.pendingRotationDeltaDeg, closeTo(0.0, 1e-6));
      expect(bridge.prepareRequests.last.srcW, 120);
      expect(bridge.prepareRequests.last.srcH, 90);
    },
  );

  test(
    'flickSend exports once from full-res source when proxy-downscaled, and rotating 90 deg after manual crop re-fits locked aspect',
    () async {
      final bridge = _ControllableCropBridge();
      SmartCropUploadPayload? sentPayload;
      final ctrl = SmartCropController(
        initialDevice: _testDevice,
        cropBridge: bridge,
        imageDecoder: _noopDecoder,
        editingProxyMaxEdge: 120,
        renderRgba: (req) async => frb.PreviewResponse(
          generation: req.generation,
          width: req.width,
          height: req.height,
          colorSchemeWire: req.colorSchemeWire,
          paletteId: 'test',
          previewRgba: Uint8List(req.width * req.height * 4),
          canonicalPixels: Uint8List(req.width * req.height),
          fingerprintHex: 'fullres-${req.generation}',
        ),
        onSend: (payload, _) async {
          sentPayload = payload;
          return const SmartCropUploadOutcome(usedPipe: true);
        },
      );
      addTearDown(ctrl.dispose);

      // Load 400x200 source -> proxy is 120x60.
      await ctrl.loadSourceRgba(
        width: 400,
        height: 200,
        rgba: Uint8List(400 * 200 * 4),
      );
      expect(ctrl.editingProxyWidth, 120);
      expect(ctrl.editingProxyHeight, 60);

      // Manual crop + Rotate 90 deg swaps oriented dimensions to 60x120 and
      // must re-fit cropRect so pixel aspect stays locked to 80/48.
      await ctrl.setManualCropRect(
        const SmartCropRect(x: 0.1, y: 0.1, width: 0.5, height: 0.6),
      );
      await ctrl.rotateBy90(clockwise: true);
      expect(ctrl.orientedWidth, 60);
      expect(ctrl.orientedHeight, 120);
      final expectedNormAspect = (80.0 / 48.0) / (60.0 / 120.0);
      expect(
        ctrl.transform.cropRect.width / ctrl.transform.cropRect.height,
        closeTo(expectedNormAspect, 1e-4),
      );

      // Interactive edits used proxy (120x60); flickSend exports once from full-res (400x200).
      bridge.prepareRequests.clear();
      bridge.cropRequests.clear();
      final outcome = await ctrl.flickSend();
      expect(outcome, isNotNull);
      expect(sentPayload, isNotNull);
      expect(bridge.prepareRequests.length, 1);
      expect(bridge.prepareRequests.single.srcW, 400);
      expect(bridge.prepareRequests.single.srcH, 200);
      expect(bridge.cropRequests.single.srcW, 200);
      expect(bridge.cropRequests.single.srcH, 400);

      // Error in cropAndResizeToExactPanel clears previewBusy and surfaces previewError.
      bridge.throwOnNextCrop = true;
      await ctrl.setManualCropRect(
        const SmartCropRect(x: 0.05, y: 0.1, width: 0.8, height: 0.24),
      );
      expect(ctrl.previewBusy, isFalse);
      expect(ctrl.previewError, contains('simulated crop failure'));
    },
  );

  test(
    'flickSend drains in-flight proxy render before full-res export and fails closed on export error',
    () async {
      final bridge = _ControllableCropBridge();
      final sentPayloads = <SmartCropUploadPayload>[];
      final ctrl = SmartCropController(
        initialDevice: _testDevice,
        cropBridge: bridge,
        imageDecoder: _noopDecoder,
        editingProxyMaxEdge: 120,
        renderRgba: (req) async => frb.PreviewResponse(
          generation: req.generation,
          width: req.width,
          height: req.height,
          colorSchemeWire: req.colorSchemeWire,
          paletteId: 'test',
          previewRgba: Uint8List(req.width * req.height * 4),
          canonicalPixels: Uint8List(req.width * req.height),
          fingerprintHex: 'gen-${req.generation}',
        ),
        onSend: (payload, _) async {
          sentPayloads.add(payload);
          return const SmartCropUploadOutcome(usedPipe: true);
        },
      );
      addTearDown(ctrl.dispose);

      // Load 400x200 source -> proxy is 120x60.
      await ctrl.loadSourceRgba(
        width: 400,
        height: 200,
        rgba: Uint8List(400 * 200 * 4),
      );

      // (a) Start an in-flight proxy crop, then immediately call flickSend().
      bridge.holdCrops = true;
      bridge.prepareRequests.clear();
      bridge.cropRequests.clear();
      unawaited(
        ctrl.setManualCropRect(
          const SmartCropRect(x: 0.1, y: 0.1, width: 0.5, height: 0.5),
        ),
      );
      await Future<void>.delayed(Duration.zero);
      expect(bridge.pendingCrops.length, 1);

      final sendFuture = ctrl.flickSend();
      await Future<void>.delayed(Duration.zero);

      // Complete the in-flight proxy crop -> flickSend drains it, then runs full-res export.
      bridge.holdCrops = false;
      bridge.pendingCrops.removeAt(0).complete(Uint8List(80 * 48 * 4));
      final outcome = await sendFuture;
      expect(outcome, isNotNull);
      expect(sentPayloads.length, 1);
      expect(bridge.prepareRequests.last.srcW, 400);
      expect(bridge.prepareRequests.last.srcH, 200);
      expect(bridge.cropRequests.last.srcW, 400);
      expect(bridge.cropRequests.last.srcH, 200);

      // (b) If full-res export fails when an older _renderedFrame exists, flickSend
      // must fail closed instead of uploading the stale frame.
      await ctrl.setManualCropRect(
        const SmartCropRect(x: 0.2, y: 0.1, width: 0.5, height: 0.5),
      );
      bridge.throwOnNextCrop = true;
      final failedOutcome = await ctrl.flickSend();
      expect(failedOutcome, isNull);
      expect(sentPayloads.length, 1);
      expect(ctrl.sendError, contains('simulated crop failure'));
    },
  );

  test(
    'high-aspect portrait screenshot targeting wide tag remains resizable without freezing',
    () {
      // 1080x2400 screenshot (srcAspect=0.45) targeting 296x128 (targetAspect=2.3125, normAspect=5.14)
      const start = SmartCropRect(x: 0.0, y: 0.4, width: 1.0, height: 0.1945);
      final shrunk = constrainAspectLockedCornerRect(
        handle: SmartCropCornerHandle.bottomRight,
        start: start,
        dx: -0.60,
        dy: -0.10,
        srcWidth: 1080,
        srcHeight: 2400,
        targetAspectRatio: 296.0 / 128.0,
      );
      expect(shrunk.width, lessThan(0.50));
      expect(
        shrunk.width / shrunk.height,
        closeTo((296.0 / 128.0) / (1080.0 / 2400.0), 1e-5),
      );
    },
  );

  test(
    'constrainAspectLockedCornerRect preserves exact normalized ratio across all 4 corners and bounds',
    () {
      // Portrait 600x1200 (srcAspect = 0.5) locked to 800x480 landscape (targetAspect = 5/3).
      // Expected normAspect = (5/3) / 0.5 = 10/3.
      const srcW = 600;
      const srcH = 1200;
      const targetAspect = 800.0 / 480.0;
      const expectedNormAspect = targetAspect / (srcW / srcH);
      const start = SmartCropRect(x: 0.1, y: 0.3, width: 0.8, height: 0.24);

      for (final handle in SmartCropCornerHandle.values) {
        for (final delta in const [
          (dx: 0.15, dy: 0.10),
          (dx: -0.25, dy: -0.15),
          (dx: 0.90, dy: 0.90), // extreme outward clamp
          (dx: -0.90, dy: -0.90), // extreme inward minExtent clamp
        ]) {
          final rect = constrainAspectLockedCornerRect(
            handle: handle,
            start: start,
            dx: delta.dx,
            dy: delta.dy,
            srcWidth: srcW,
            srcHeight: srcH,
            targetAspectRatio: targetAspect,
          );
          expect(rect.x, greaterThanOrEqualTo(0.0));
          expect(rect.y, greaterThanOrEqualTo(0.0));
          expect(rect.right, lessThanOrEqualTo(1.0 + 1e-9));
          expect(rect.bottom, lessThanOrEqualTo(1.0 + 1e-9));
          expect(
            rect.width / rect.height,
            closeTo(expectedNormAspect, 1e-6),
            reason: 'handle=$handle delta=$delta broke normalized aspect ratio',
          );
        }
      }

      // Free (null targetAspectRatio) allows independent aspect changes.
      final freeRect = constrainAspectLockedCornerRect(
        handle: SmartCropCornerHandle.bottomRight,
        start: const SmartCropRect(x: 0.1, y: 0.1, width: 0.5, height: 0.5),
        dx: 0.3,
        dy: -0.2,
        srcWidth: srcW,
        srcHeight: srcH,
        targetAspectRatio: null,
      );
      expect(freeRect.width, closeTo(0.8, 1e-6));
      expect(freeRect.height, closeTo(0.3, 1e-6));
    },
  );

  testWidgets(
    'SmartCropStudioPanel locks ancestor ScrollView on pointer down, keeps pill bar below viewport, and resets on cancel',
    (tester) async {
      final bridge = _ControllableCropBridge();
      final ctrl = SmartCropController(
        initialDevice: _testDevice,
        cropBridge: bridge,
        imageDecoder: _noopDecoder,
        renderRgba: (req) async => frb.PreviewResponse(
          generation: req.generation,
          width: req.width,
          height: req.height,
          colorSchemeWire: req.colorSchemeWire,
          paletteId: 'test',
          previewRgba: Uint8List(req.width * req.height * 4),
          canonicalPixels: Uint8List(req.width * req.height),
          fingerprintHex: 'ui',
        ),
      );
      addTearDown(ctrl.dispose);

      await tester.runAsync(
        () => ctrl.loadSourceRgba(
          width: 120,
          height: 80,
          rgba: Uint8List(120 * 80 * 4),
        ),
      );

      var scrollLocked = false;
      await tester.pumpWidget(
        MaterialApp(
          theme: buildStudioTheme(),
          home: Scaffold(
            body: StatefulBuilder(
              builder: (context, setState) {
                return SingleChildScrollView(
                  key: const ValueKey('test_outer_scroll'),
                  physics: scrollLocked
                      ? const NeverScrollableScrollPhysics()
                      : null,
                  child: SmartCropStudioPanel(
                    controller: ctrl,
                    onPointerDragStateChanged: (locked) =>
                        setState(() => scrollLocked = locked),
                  ),
                );
              },
            ),
          ),
        ),
      );
      await tester.pump();

      // Floating pill bar sits cleanly below the crop viewport container (no corner overlap).
      final viewportRect = tester.getRect(
        find.byKey(const ValueKey('smart_crop_viewport')),
      );
      final pillRect = tester.getRect(
        find.byKey(const ValueKey('smart_crop_floating_bar')),
      );
      expect(pillRect.top, greaterThanOrEqualTo(viewportRect.bottom));

      // Pointer down on viewport immediately locks SingleChildScrollView before drag starts.
      final cropsBefore = bridge.cropCalls;
      final gesture = await tester.startGesture(viewportRect.center);
      await tester.pump();
      expect(scrollLocked, isTrue);

      // Drag updates repaint draft locally with ZERO FFI calls.
      await gesture.moveBy(const Offset(18, 12));
      await tester.pump();
      await gesture.moveBy(const Offset(12, 8));
      await tester.pump();
      expect(bridge.cropCalls, cropsBefore);

      // Pointer cancel unlocks scroll and discards draft without committing FFI.
      await gesture.cancel();
      await tester.pump();
      expect(scrollLocked, isFalse);
      expect(bridge.cropCalls, cropsBefore);

      // Pointer down + drag + release commits exactly once.
      final gesture2 = await tester.startGesture(viewportRect.center);
      await tester.pump();
      expect(scrollLocked, isTrue);
      await gesture2.moveBy(const Offset(15, 10));
      await tester.pump();
      expect(bridge.cropCalls, cropsBefore);
      await gesture2.up();
      await tester.pumpAndSettle();
      expect(scrollLocked, isFalse);
      expect(bridge.cropCalls, cropsBefore + 1);

      // Dial pointer down locks scroll and commits rotation on pointer release.
      final dialRect = tester.getRect(find.byType(RadialRotationDial));
      final preparesBefore = bridge.prepareCalls;
      final dialGesture = await tester.startGesture(
        dialRect.center + const Offset(28, 0),
      );
      await tester.pump();
      expect(scrollLocked, isTrue);
      await dialGesture.moveTo(dialRect.center + const Offset(20, 20));
      await tester.pump();
      expect(bridge.prepareCalls, preparesBefore);
      await dialGesture.up();
      await tester.pumpAndSettle();
      expect(scrollLocked, isFalse);
      expect(bridge.prepareCalls, preparesBefore + 1);
    },
  );
}
