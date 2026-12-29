// ignore_for_file: deprecated_member_use
import 'dart:async';
import 'dart:typed_data';

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:opendisplay_studio/src/rust/api.dart' as frb;
import 'package:opendisplay_studio/src/theme/studio_theme.dart';
import 'package:opendisplay_studio/src/widgets/dither_loupe_controller.dart';
import 'package:opendisplay_studio/src/widgets/split_curtain_dither_loupe.dart';

Uint8List _makeSolidRgba(int width, int height, int r, int g, int b) {
  final out = Uint8List(width * height * 4);
  for (var i = 0; i < width * height; i++) {
    final o = i * 4;
    out[o] = r;
    out[o + 1] = g;
    out[o + 2] = b;
    out[o + 3] = 255;
  }
  return out;
}

Uint8List _makeCheckerRgba(int width, int height) {
  final out = Uint8List(width * height * 4);
  for (var y = 0; y < height; y++) {
    for (var x = 0; x < width; x++) {
      final o = (y * width + x) * 4;
      final dark = ((x + y) & 1) == 0;
      out[o] = dark ? 24 : 235;
      out[o + 1] = dark ? 22 : 232;
      out[o + 2] = dark ? 20 : 225;
      out[o + 3] = 255;
    }
  }
  return out;
}

frb.PreviewResponse _fakeResponse(
  frb.PreviewRequest req, {
  String? fingerprintHex,
  Uint8List? previewRgba,
}) {
  return frb.PreviewResponse(
    generation: req.generation,
    width: req.width,
    height: req.height,
    colorSchemeWire: req.colorSchemeWire,
    paletteId: 'spectra_7_3_6color_v2',
    previewRgba: previewRgba ?? _makeCheckerRgba(req.width, req.height),
    canonicalPixels: Uint8List(req.width * req.height),
    fingerprintHex: fingerprintHex ?? 'fp-gen-${req.generation}',
  );
}

void main() {
  testWidgets(
    'OD-48 synchronized viewports, split toggle, zoom presets, and draggable curtain',
    (tester) async {
      final capturedRequests = <frb.PreviewRequest>[];
      final controller = DitherLoupeController(
        panelWidth: 16,
        panelHeight: 12,
        colorSchemeWire: 1, // BWR
        renderRgba: (req) async {
          capturedRequests.add(req);
          return _fakeResponse(req);
        },
      );
      addTearDown(controller.dispose);

      await tester.runAsync(() async {
        await controller.setSourceRgba(_makeSolidRgba(16, 12, 180, 90, 60));
        // Allow decodeImageFromPixels callbacks to settle.
        await Future<void>.delayed(const Duration(milliseconds: 30));
      });

      await tester.pumpWidget(
        MaterialApp(
          theme: buildStudioTheme(),
          home: Scaffold(
            body: SingleChildScrollView(
              padding: const EdgeInsets.all(16),
              child: SplitCurtainDitherLoupe(controller: controller),
            ),
          ),
        ),
      );
      await tester.pumpAndSettle();

      // Default toolbar state: 100% (Fit) & Split Comparison View enabled.
      expect(find.text('E-Paper Render Preview'), findsOneWidget);
      expect(find.byKey(const ValueKey('loupe_zoom_readout')), findsOneWidget);
      expect(find.text('100% (Fit)'), findsOneWidget);
      expect(find.text('Split Comparison View'), findsOneWidget);
      expect(find.byKey(const ValueKey('loupe_source_clip')), findsOneWidget);
      expect(
        find.byKey(const ValueKey('split_curtain_handle')),
        findsOneWidget,
      );

      // Apply zoom + pan and verify source & dithered Transform matrices match identically.
      final viewportBox = tester.renderObject<RenderBox>(
        find.byKey(const ValueKey('split_curtain_viewport')),
      );
      final vpSize = viewportBox.size;
      controller.setZoomPreset(2.0, viewportSize: vpSize);
      await tester.pump();

      expect(find.text('200%'), findsOneWidget);
      final srcTransform = tester.widget<Transform>(
        find.byKey(const ValueKey('loupe_source_transform')),
      );
      final dithTransform = tester.widget<Transform>(
        find.byKey(const ValueKey('loupe_dithered_transform')),
      );
      expect(
        srcTransform.transform.storage,
        equals(dithTransform.transform.storage),
      );
      expect(controller.zoomScale, closeTo(2.0, 0.01));

      // Pan via scale-pan API and re-verify exact lockstep transform.
      final beforePan = Matrix4.copy(controller.viewportTransform.value);
      controller.applyScalePan(
        startMatrix: beforePan,
        scaleFactor: 1.5,
        startFocalPoint: Offset(vpSize.width * 0.5, vpSize.height * 0.5),
        currentFocalPoint: Offset(vpSize.width * 0.4, vpSize.height * 0.45),
        viewportSize: vpSize,
      );
      await tester.pump();
      expect(controller.zoomScale, closeTo(3.0, 0.01));
      final srcAfterPan = tester.widget<Transform>(
        find.byKey(const ValueKey('loupe_source_transform')),
      );
      final dithAfterPan = tester.widget<Transform>(
        find.byKey(const ValueKey('loupe_dithered_transform')),
      );
      expect(
        srcAfterPan.transform.storage,
        equals(dithAfterPan.transform.storage),
      );

      // Drag split curtain handle right and verify curtainPosition moves without shifting viewport pan/zoom.
      final matrixBeforeDrag = Matrix4.copy(controller.viewportTransform.value);
      final startCurtain = controller.curtainPosition;
      await tester.drag(
        find.byKey(const ValueKey('split_curtain_handle')),
        const Offset(80, 0),
      );
      await tester.pump();
      expect(controller.curtainPosition, greaterThan(startCurtain));
      expect(controller.curtainPosition, lessThanOrEqualTo(1.0));
      expect(
        controller.viewportTransform.value.storage,
        equals(matrixBeforeDrag.storage),
      );

      // Toggle Split Comparison View OFF: source clip and handle hide; dithered view stays zoomed.
      await tester.tap(find.byKey(const ValueKey('split_comparison_toggle')));
      await tester.pump();
      expect(controller.splitComparisonEnabled, isFalse);
      expect(find.byKey(const ValueKey('loupe_source_clip')), findsNothing);
      expect(find.byKey(const ValueKey('split_curtain_handle')), findsNothing);
      expect(
        find.byKey(const ValueKey('loupe_dithered_transform')),
        findsOneWidget,
      );

      // Double-tap resets zoom to 100% (Fit).
      await tester.tap(find.byKey(const ValueKey('loupe_pan_zoom_surface')));
      await tester.pump(const Duration(milliseconds: 50));
      await tester.tap(find.byKey(const ValueKey('loupe_pan_zoom_surface')));
      await tester.pumpAndSettle();
      expect(controller.isFitZoom, isTrue);
      expect(find.text('100% (Fit)'), findsOneWidget);
    },
  );

  testWidgets(
    'OD-48 binds Exposure, Contrast, Saturation, Tone-Map Knee, Algorithm and drops stale previews during rapid changes',
    (tester) async {
      final pending = <BigInt, Completer<frb.PreviewResponse>>{};
      final requests = <frb.PreviewRequest>[];

      final controller = DitherLoupeController(
        panelWidth: 16,
        panelHeight: 12,
        colorSchemeWire: 4, // Spectra 6
        renderRgba: (req) {
          requests.add(req);
          final c = Completer<frb.PreviewResponse>();
          pending[req.generation] = c;
          return c.future;
        },
        // Use a no-op decoder so we focus deterministically on Rust generation fencing.
        imageDecoder: (_, _, _, _) {},
      );
      addTearDown(controller.dispose);

      // Kick off gen 1 (initial source), then rapidly change all 5 parameters
      // before earlier requests resolve.
      final f1 = controller.setSourceRgba(
        _makeSolidRgba(16, 12, 120, 120, 120),
      );
      final f2 = controller.setExposure(1.25);
      final f3 = controller.setContrast(1.40);
      final f4 = controller.setSaturation(1.60);
      final f5 = controller.setToneMapKnee(0.55);
      final f6 = controller.setAlgorithm('atkinson');

      expect(requests.length, 6);
      expect(controller.generation, BigInt.from(6));

      // Verify exact bound parameters on the newest request (gen 6).
      final latestReq = requests.last;
      expect(latestReq.generation, BigInt.from(6));
      expect(latestReq.exposure, closeTo(1.25, 1e-9));
      expect(latestReq.contrast, closeTo(1.40, 1e-9));
      expect(latestReq.saturation, closeTo(1.60, 1e-9));
      expect(latestReq.toneMapKnee, closeTo(0.55, 1e-9));
      expect(latestReq.algorithm, 'atkinson');

      // Complete out of order: newest (gen 6) first, then stale gen 2 (error), then stale gen 1, 3, 4, 5.
      pending[BigInt.from(6)]!.complete(
        _fakeResponse(requests[5], fingerprintHex: 'fp-newest-atkinson'),
      );
      await f6;
      expect(controller.appliedGeneration, BigInt.from(6));
      expect(controller.latestResponse?.fingerprintHex, 'fp-newest-atkinson');
      expect(controller.previewBusy, isFalse);
      expect(controller.previewError, isNull);

      pending[BigInt.from(2)]!.completeError(StateError('stale failure'));
      pending[BigInt.from(1)]!.complete(
        _fakeResponse(requests[0], fingerprintHex: 'fp-stale-1'),
      );
      pending[BigInt.from(3)]!.complete(
        _fakeResponse(requests[2], fingerprintHex: 'fp-stale-3'),
      );
      pending[BigInt.from(4)]!.complete(
        _fakeResponse(requests[3], fingerprintHex: 'fp-stale-4'),
      );
      pending[BigInt.from(5)]!.complete(
        _fakeResponse(requests[4], fingerprintHex: 'fp-stale-5'),
      );
      await Future.wait([f1, f2, f3, f4, f5]);

      // Newest selection MUST remain intact; all 5 stale completions dropped.
      expect(controller.appliedGeneration, BigInt.from(6));
      expect(controller.latestResponse?.fingerprintHex, 'fp-newest-atkinson');
      expect(controller.previewError, isNull);
      expect(controller.staleResponsesDropped, 5);

      // Render UI and verify numeric readout pills and selected algorithm card reflect latest state.
      await tester.pumpWidget(
        MaterialApp(
          theme: buildStudioTheme(),
          home: Scaffold(
            body: SingleChildScrollView(
              child: SplitCurtainDitherLoupe(controller: controller),
            ),
          ),
        ),
      );
      await tester.pump();

      expect(find.text('1.25'), findsOneWidget);
      expect(find.text('140%'), findsOneWidget);
      expect(find.text('160%'), findsOneWidget);
      expect(find.text('55%'), findsOneWidget);
      expect(find.text('Atkinson (High Contrast)'), findsOneWidget);
      // Dispose before testWidgets pending-timer check since gen 6 scheduled a refine timer.
      controller.dispose();
    },
  );

  testWidgets(
    'OD-48 60 FPS interaction frame-timing benchmark at 800x480 representative panel size',
    (tester) async {
      // Representative device & frame size: 7.3" Spectra 6 / 800x480 px.
      const int repWidth = 800;
      const int repHeight = 480;
      const int framesToMeasure = 60;
      const double frameBudgetMs = 16.67;

      final sourceRgba = _makeSolidRgba(repWidth, repHeight, 190, 130, 85);
      final ditheredRgba = _makeCheckerRgba(repWidth, repHeight);

      final controller = DitherLoupeController(
        panelWidth: repWidth,
        panelHeight: repHeight,
        colorSchemeWire: 4, // Spectra 6
        renderRgba: (req) async =>
            _fakeResponse(req, previewRgba: ditheredRgba),
      );
      addTearDown(controller.dispose);

      await tester.runAsync(() async {
        await controller.setSourceRgba(sourceRgba);
        // Wait for both 800x480 ui.Image decodes to complete.
        for (var i = 0; i < 40; i++) {
          if (controller.sourceImage != null &&
              controller.ditheredImage != null) {
            break;
          }
          await Future<void>.delayed(const Duration(milliseconds: 10));
        }
      });
      expect(controller.sourceImage, isNotNull);
      expect(controller.ditheredImage, isNotNull);
      expect(controller.sourceImage!.width, repWidth);
      expect(controller.sourceImage!.height, repHeight);
      expect(controller.ditheredImage!.width, repWidth);
      expect(controller.ditheredImage!.height, repHeight);

      await tester.pumpWidget(
        MaterialApp(
          theme: buildStudioTheme(),
          home: Scaffold(
            body: SingleChildScrollView(
              padding: const EdgeInsets.all(12),
              child: SplitCurtainDitherLoupe(
                controller: controller,
                showControls: false,
                viewportMaxHeight: 420,
              ),
            ),
          ),
        ),
      );
      await tester.pumpAndSettle();

      final viewportSize = tester
          .renderObject<RenderBox>(
            find.byKey(const ValueKey('split_curtain_viewport')),
          )
          .size;

      // Warm up 5 frames before measuring.
      for (var i = 0; i < 5; i++) {
        controller.setCurtainPosition(0.2 + i * 0.1);
        await tester.pump();
      }

      final frameTimesMs = <double>[];
      final sw = Stopwatch();
      for (var i = 0; i < framesToMeasure; i++) {
        final t = i / (framesToMeasure - 1);
        // Interleave curtain drag + synchronized pinch/pan zoom each frame.
        final scale = 1.0 + 3.0 * t; // 100% -> 400%
        final curtain = 0.15 + 0.70 * t; // 15% -> 85%
        sw
          ..reset()
          ..start();
        controller.setZoomPreset(scale, viewportSize: viewportSize);
        controller.setCurtainPosition(curtain);
        await tester.pump();
        sw.stop();
        frameTimesMs.add(sw.elapsedMicroseconds / 1000.0);
      }

      final sorted = [...frameTimesMs]..sort();
      final minMs = sorted.first;
      final medianMs = sorted[sorted.length ~/ 2];
      final p95Ms =
          sorted[(sorted.length * 0.95).floor().clamp(0, sorted.length - 1)];
      final maxMs = sorted.last;
      final avgMs = frameTimesMs.reduce((a, b) => a + b) / frameTimesMs.length;

      // Report frame timing evidence clearly in test output.
      // ignore: avoid_print
      print(
        'OD-48 frame timing (800x480 Spectra 6, $framesToMeasure interactive frames): '
        'min=${minMs.toStringAsFixed(2)}ms, '
        'median=${medianMs.toStringAsFixed(2)}ms, '
        'avg=${avgMs.toStringAsFixed(2)}ms, '
        'p95=${p95Ms.toStringAsFixed(2)}ms, '
        'max=${maxMs.toStringAsFixed(2)}ms '
        '(60 FPS budget=${frameBudgetMs.toStringAsFixed(2)}ms)',
      );

      expect(
        p95Ms,
        lessThan(frameBudgetMs),
        reason:
            'p95 interactive frame time (${p95Ms.toStringAsFixed(2)}ms) '
            'must stay within 16.67ms (60 FPS) at 800x480',
      );
    },
  );

  testWidgets(
    'OD-48 encoded source mode populates both sourceImage and ditheredImage and renders 3-column desktop layout cleanly',
    (tester) async {
      tester.view.physicalSize = const Size(1280, 900);
      tester.view.devicePixelRatio = 1.0;
      addTearDown(tester.view.reset);

      frb.EncodedPreviewRequest? lastEncodedReq;
      int encodedCallCount = 0;
      final rgbaRequests = <frb.PreviewRequest>[];
      final controller = DitherLoupeController(
        panelWidth: 24,
        panelHeight: 16,
        colorSchemeWire: 1,
        renderEncoded: (req) async {
          encodedCallCount += 1;
          lastEncodedReq = req;
          return frb.PreviewResponse(
            generation: req.generation,
            width: req.width,
            height: req.height,
            colorSchemeWire: req.colorSchemeWire,
            paletteId: 'ideal_bwr',
            previewRgba: _makeCheckerRgba(req.width, req.height),
            canonicalPixels: Uint8List(req.width * req.height),
            fingerprintHex: 'encoded-fp-${req.generation}',
            sourceRgba: _makeSolidRgba(req.width, req.height, 210, 120, 70),
          );
        },
        renderRgba: (req) async {
          rgbaRequests.add(req);
          return _fakeResponse(req);
        },
      );
      addTearDown(controller.dispose);

      await tester.runAsync(() async {
        await controller.setEncodedSource(Uint8List.fromList([1, 2, 3, 4]));
        for (var i = 0; i < 30; i++) {
          if (controller.sourceImage != null &&
              controller.ditheredImage != null) {
            break;
          }
          await Future<void>.delayed(const Duration(milliseconds: 10));
        }
      });

      expect(lastEncodedReq, isNotNull);
      expect(encodedCallCount, 1);
      expect(controller.hasCachedDecodedSource, isTrue);
      expect(lastEncodedReq!.toneMapKnee, closeTo(0.0, 1e-9));
      expect(controller.sourceImage, isNotNull);
      expect(controller.ditheredImage, isNotNull);

      await tester.pumpWidget(
        MaterialApp(
          theme: buildStudioTheme(),
          home: Scaffold(
            body: SingleChildScrollView(
              padding: const EdgeInsets.all(16),
              child: SplitCurtainDitherLoupe(controller: controller),
            ),
          ),
        ),
      );
      await tester.pumpAndSettle();

      // Verify 3-column desktop layout renders all sections with zero overflow.
      expect(find.text('Tone & Color Adjustments'), findsOneWidget);
      expect(find.text('E-Paper Render Preview'), findsOneWidget);
      expect(find.text('Dithering Engines & Kernels'), findsOneWidget);
      expect(find.byKey(const ValueKey('loupe_source_clip')), findsOneWidget);

      // Tap Stucki algorithm card and verify cached source_rgba routes through
      // renderRgba without re-decoding encoded bytes.
      await tester.tap(find.byKey(const ValueKey('loupe_algorithm_stucki')));
      await tester.pumpAndSettle();
      expect(controller.params.algorithm, 'stucki');
      expect(encodedCallCount, 1);
      expect(rgbaRequests, isNotEmpty);
      expect(rgbaRequests.last.algorithm, 'stucki');
    },
  );

  testWidgets(
    'Two-stage progressive preview runs fast pass then settled DBS refine, cancels stale refine, caches source_rgba, and wires Auto Contrast',
    (tester) async {
      final encodedReqs = <frb.EncodedPreviewRequest>[];
      final rgbaReqs = <frb.PreviewRequest>[];
      final pendingRgba = <BigInt, Completer<frb.PreviewResponse>>{};

      final controller = DitherLoupeController(
        panelWidth: 16,
        panelHeight: 12,
        colorSchemeWire: 4, // Spectra 6 (supports DBS refinement)
        refineDelay: const Duration(milliseconds: 250),
        renderEncoded: (req) async {
          encodedReqs.add(req);
          return frb.PreviewResponse(
            generation: req.generation,
            width: req.width,
            height: req.height,
            colorSchemeWire: req.colorSchemeWire,
            paletteId: 'spectra_7_3_6color_v2',
            previewRgba: _makeCheckerRgba(req.width, req.height),
            canonicalPixels: Uint8List(req.width * req.height),
            fingerprintHex: 'enc-${req.generation}',
            sourceRgba: _makeSolidRgba(req.width, req.height, 140, 120, 100),
          );
        },
        renderRgba: (req) {
          rgbaReqs.add(req);
          final c = Completer<frb.PreviewResponse>();
          pendingRgba[req.generation] = c;
          return c.future;
        },
        imageDecoder: (_, _, _, _) {},
      );
      addTearDown(controller.dispose);

      // 1) Initial encoded load decodes once with fast pass (refineDithering: false)
      //    and caches source_rgba.
      await controller.setEncodedSource(
        Uint8List.fromList([0x89, 0x50, 0x4E, 0x47]),
      );
      expect(encodedReqs.length, 1);
      expect(encodedReqs.single.refineDithering, isFalse);
      expect(controller.hasCachedDecodedSource, isTrue);
      expect(controller.isRefining, isFalse);
      expect(controller.isRefined, isFalse);

      await tester.pumpWidget(
        MaterialApp(
          theme: buildStudioTheme(),
          home: Scaffold(
            body: SingleChildScrollView(
              child: SplitCurtainDitherLoupe(controller: controller),
            ),
          ),
        ),
      );
      await tester.pump();
      expect(find.text('Measured: spectra_7_3_6color_v2'), findsOneWidget);

      // 2) Before the 250ms refine timer fires, tap Auto Contrast toggle:
      //    cancels pending refine, uses cached source_rgba (zero re-decode!),
      //    and dispatches fast pass with autoContrast: true, refineDithering: false.
      await tester.pump(const Duration(milliseconds: 100));
      expect(rgbaReqs, isEmpty);

      final autoContrastFinder = find.byKey(
        const ValueKey('loupe_auto_contrast_toggle'),
      );
      await tester.ensureVisible(autoContrastFinder);
      await tester.pump();
      await tester.tap(autoContrastFinder);
      await tester.pump();
      expect(controller.params.autoContrast, isTrue);
      expect(encodedReqs.length, 1); // Still only 1 decode!
      expect(rgbaReqs.length, 1);
      expect(rgbaReqs.last.autoContrast, isTrue);
      expect(rgbaReqs.last.refineDithering, isFalse);

      final fastAutoContrastGen = rgbaReqs.last.generation;
      pendingRgba[fastAutoContrastGen]!.complete(
        _fakeResponse(rgbaReqs.last, fingerprintHex: 'fast-ac'),
      );
      await tester.pump();
      expect(controller.latestResponse?.fingerprintHex, 'fast-ac');
      expect(controller.isRefining, isFalse);

      // 3) Let 250ms settle -> DBS refinement pass starts via cached renderRgba
      //    with refineDithering: true and displays 'Refining…'.
      await tester.pump(const Duration(milliseconds: 250));
      expect(encodedReqs.length, 1);
      expect(rgbaReqs.length, 2);
      expect(rgbaReqs.last.refineDithering, isTrue);
      expect(rgbaReqs.last.autoContrast, isTrue);
      expect(controller.isRefining, isTrue);
      expect(
        find.byKey(const ValueKey('loupe_refining_indicator')),
        findsOneWidget,
      );
      expect(find.text('Refining…'), findsOneWidget);

      // 4) New adjustment arrives while DBS refine is in-flight -> supersedes it.
      final staleRefineGen = rgbaReqs.last.generation;
      unawaited(controller.setExposure(1.2));
      await tester.pump();
      expect(rgbaReqs.length, 3);
      expect(rgbaReqs.last.refineDithering, isFalse);
      expect(rgbaReqs.last.exposure, closeTo(1.2, 1e-9));
      expect(controller.isRefining, isFalse);

      // Late completion of the superseded refine pass must be dropped.
      pendingRgba[staleRefineGen]!.complete(
        _fakeResponse(rgbaReqs[1], fingerprintHex: 'stale-refine'),
      );
      await tester.pump();
      expect(controller.staleResponsesDropped, 1);
      expect(controller.latestResponse?.fingerprintHex, 'fast-ac');

      // Complete the new fast pass, then let the settled refine pass complete.
      final newFastGen = rgbaReqs.last.generation;
      pendingRgba[newFastGen]!.complete(
        _fakeResponse(rgbaReqs.last, fingerprintHex: 'fast-exp-1.2'),
      );
      await tester.pump();
      expect(controller.latestResponse?.fingerprintHex, 'fast-exp-1.2');

      await tester.pump(const Duration(milliseconds: 250));
      expect(rgbaReqs.length, 4);
      expect(rgbaReqs.last.refineDithering, isTrue);
      expect(rgbaReqs.last.exposure, closeTo(1.2, 1e-9));
      final finalRefineGen = rgbaReqs.last.generation;
      pendingRgba[finalRefineGen]!.complete(
        _fakeResponse(rgbaReqs.last, fingerprintHex: 'refined-exp-1.2'),
      );
      await tester.pump();

      expect(controller.isRefining, isFalse);
      expect(controller.isRefined, isTrue);
      expect(controller.latestResponse?.fingerprintHex, 'refined-exp-1.2');
      expect(
        find.byKey(const ValueKey('loupe_refining_indicator')),
        findsNothing,
      );
      expect(find.text('Measured: spectra_7_3_6color_v2'), findsOneWidget);

      // 5) Changing target dimensions invalidates cached source_rgba and re-decodes once.
      await controller.setTarget(
        panelWidth: 32,
        panelHeight: 24,
        colorSchemeWire: 4,
      );
      expect(encodedReqs.length, 2);
      expect(encodedReqs.last.width, 32);
      expect(encodedReqs.last.height, 24);
      expect(encodedReqs.last.refineDithering, isFalse);
      // Cancel pending refine timer before testWidgets invariant check.
      controller.dispose();
    },
  );

  testWidgets(
    'SplitCurtainViewport handles narrow <2px viewportWidth without clamp ArgumentError',
    (tester) async {
      final controller = DitherLoupeController(
        panelWidth: 16,
        panelHeight: 12,
        colorSchemeWire: 1,
        renderRgba: (req) async => _fakeResponse(req),
      );
      addTearDown(controller.dispose);

      await tester.runAsync(() async {
        await controller.setSourceRgba(_makeSolidRgba(16, 12, 180, 90, 60));
        await Future<void>.delayed(const Duration(milliseconds: 30));
      });

      await tester.pumpWidget(
        MaterialApp(
          home: Scaffold(
            body: SizedBox(
              width: 1,
              height: 1,
              child: SplitCurtainViewport(
                controller: controller,
                viewportSize: const Size(1, 1),
              ),
            ),
          ),
        ),
      );
      await tester.pump();
      expect(tester.takeException(), isNull);
    },
  );
}
