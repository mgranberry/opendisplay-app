// ignore_for_file: deprecated_member_use
import 'dart:async';
import 'dart:typed_data';
import 'dart:ui' as ui;

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:opendisplay_studio/src/rust/api.dart' as frb;
import 'package:opendisplay_studio/src/screens/photo_studio_screen.dart';
import 'package:opendisplay_studio/src/studio/photo_studio_controller.dart';
import 'package:opendisplay_studio/src/studio/photo_studio_workbench.dart';
import 'package:opendisplay_studio/src/studio/radial_rotation_dial.dart';
import 'package:opendisplay_studio/src/studio/smart_crop_models.dart';
import 'package:opendisplay_studio/src/studio/smart_crop_viewport.dart';
import 'package:opendisplay_studio/src/theme/studio_theme.dart';
import 'package:opendisplay_studio/src/widgets/physical_epaper_preview.dart';
import 'package:opendisplay_studio/src/widgets/split_curtain_dither_loupe.dart';

import 'support/rust_mirror_store_test_helper.dart';

/// Synchronous deterministic 1x1 `ui.Image` decoder for fast widget tests.
void _testRgbaDecoder(
  Uint8List pixels,
  int width,
  int height,
  void Function(ui.Image image) onDecoded,
) {
  final recorder = ui.PictureRecorder();
  final canvas = ui.Canvas(recorder);
  final paint = ui.Paint()
    ..color = pixels.length >= 3
        ? ui.Color.fromARGB(255, pixels[0], pixels[1], pixels[2])
        : const ui.Color(0xFFE8E6DF);
  canvas.drawRect(const ui.Rect.fromLTWH(0, 0, 4, 4), paint);
  final picture = recorder.endRecording();
  final img = picture.toImageSync(4, 4);
  picture.dispose();
  onDecoded(img);
}

frb.PreviewResponse _solidResponse(frb.PreviewRequest req, int r, int g, int b) {
  final rgba = Uint8List(req.width * req.height * 4);
  for (var i = 0; i < rgba.length; i += 4) {
    rgba[i] = r;
    rgba[i + 1] = g;
    rgba[i + 2] = b;
    rgba[i + 3] = 255;
  }
  return frb.PreviewResponse(
    generation: req.generation,
    width: req.width,
    height: req.height,
    paletteId: req.paletteName ?? 'test-${req.colorSchemeWire}',
    previewRgba: rgba,
    canonicalPixels: Uint8List(req.width * req.height),
    fingerprintHex: 'test-${req.generation}-${req.algorithm}',
    colorSchemeWire: req.colorSchemeWire,
  );
}

Widget _wrapStudio(Widget child, {required Size size}) {
  return MaterialApp(
    theme: buildStudioTheme(),
    home: MediaQuery(
      data: MediaQueryData(size: size),
      child: Scaffold(
        body: SizedBox(width: size.width, height: size.height, child: child),
      ),
    ),
  );
}

void main() {
  setUpAll(() async {
    await ensureTestRustLib();
  });

  group('OD-130 Photo Studio mobile 2-step flow (< 768 px)', () {
    testWidgets(
      'Step 1 Select & Rotate -> Step 2 E-Paper Filter -> Send to Tag',
      (tester) async {
        PhotoStudioSendRequest? capturedSend;
        var showAllTapped = false;

        final controller = PhotoStudioController(
          debounce: Duration.zero,
          autoLoadInitialSample: false,
          imageDecoder: _testRgbaDecoder,
          onShowAllGallery: () => showAllTapped = true,
          onSendToTag: (req) async {
            capturedSend = req;
            return PhotoStudioSendResult(
              summaryMessage: 'Sent ${req.algorithm} to ${req.panel.name}',
            );
          },
        );
        addTearDown(controller.dispose);
        await tester.runAsync(
          () => controller.selectSampleAsset(controller.sampleAssets.first.id),
        );

        await tester.binding.setSurfaceSize(const Size(412, 892));
        addTearDown(() => tester.binding.setSurfaceSize(null));

        await tester.pumpWidget(
          _wrapStudio(
            PhotoStudioWorkbench(
              controller: controller,
              preferFallbackPreview: true,
            ),
            size: const Size(412, 892),
          ),
        );
        await tester.pumpAndSettle();

        // Step 1: Select & Rotate is active.
        expect(find.byKey(const ValueKey('photo_studio_mobile_flow')), findsOneWidget);
        expect(find.byKey(const ValueKey('photo_studio_mobile_step_select')), findsOneWidget);
        expect(find.byType(SmartCropViewport), findsOneWidget);
        expect(find.byType(RadialRotationDial), findsOneWidget);
        expect(find.text('Living Room Desk · 4.2" Red & Black'), findsOneWidget);
        expect(find.text('Gallery quick-picker'), findsOneWidget);

        // Exercise Rotate 90°, Rotate 180°, Fit to Screen, Crop 4:3.
        await tester.tap(find.byKey(const ValueKey('mobile_rotate_90_btn')));
        await tester.pumpAndSettle();
        expect(controller.smartCrop.transform.rotationDeg, closeTo(90.0, 0.1));

        await tester.tap(find.byKey(const ValueKey('mobile_rotate_180_btn')));
        await tester.pumpAndSettle();
        expect(controller.smartCrop.transform.rotationDeg, closeTo(-90.0, 0.1));

        await tester.tap(find.byKey(const ValueKey('mobile_fit_screen_btn')));
        await tester.pumpAndSettle();
        expect(controller.smartCrop.transform.fitMode, SmartCropFitMode.contain);

        await tester.tap(find.byKey(const ValueKey('mobile_crop_4x3_btn')));
        await tester.pumpAndSettle();
        expect(
          controller.smartCrop.transform.aspectPreset,
          SmartCropAspectPreset.ratio4x3,
        );

        // Select a second photo from the gallery quick-picker strip & tap Show All.
        await tester.tap(find.byKey(const ValueKey('gallery_sample_mountain-dusk')));
        await tester.pumpAndSettle();
        expect(controller.selectedSampleId, 'mountain-dusk');

        await tester.tap(find.byKey(const ValueKey('mobile_gallery_show_all_btn')));
        await tester.pump();
        expect(showAllTapped, isTrue);

        // Advance to Step 2: E-Paper Filter.
        await tester.tap(find.byKey(const ValueKey('mobile_customize_epaper_cta')));
        await tester.pumpAndSettle();

        expect(find.byKey(const ValueKey('photo_studio_mobile_step_filter')), findsOneWidget);
        expect(find.byType(PhysicalEpaperPreview), findsOneWidget);
        expect(find.byKey(const ValueKey('mobile_panel_type_dropdown')), findsOneWidget);
        expect(find.byKey(const ValueKey('mobile_color_palette_selector')), findsOneWidget);
        expect(find.byKey(const ValueKey('mobile_contrast_slider')), findsOneWidget);
        expect(find.byKey(const ValueKey('mobile_lightness_slider')), findsOneWidget);
        expect(find.byKey(const ValueKey('mobile_sharpening_slider')), findsOneWidget);
        expect(find.byKey(const ValueKey('mobile_dither_pattern_selector')), findsOneWidget);

        // Switch Color Palette to Classic Black & White and Dither Pattern to Retro.
        await tester.tap(find.text('Classic Black & White'));
        await tester.pumpAndSettle();
        expect(controller.palette, PhotoStudioColorPalette.classicBw);

        await tester.drag(find.byType(ListView), const Offset(0, -320));
        await tester.pumpAndSettle();
        await tester.tap(find.text('Retro'));
        await tester.pumpAndSettle();
        expect(controller.selectedAlgorithm, 'ordered');

        // Wait for real Rust smart-crop + dither preview to finish.
        await tester.runAsync(
          () => Future<void>.delayed(const Duration(milliseconds: 250)),
        );
        await tester.pumpAndSettle();

        // Tap Send to Tag CTA and verify exact request + status banner.
        await tester.tap(find.byKey(const ValueKey('mobile_send_to_tag_cta')));
        await tester.pump(const Duration(milliseconds: 50));

        expect(capturedSend, isNotNull);
        expect(capturedSend!.palette, PhotoStudioColorPalette.classicBw);
        expect(capturedSend!.algorithm, 'ordered');
        expect(capturedSend!.renderedFrame, isNotNull);
        expect(
          find.text('Sent ordered to Living Room Desk'),
          findsOneWidget,
        );

        // Navigate back to Step 1.
        await tester.tap(find.byKey(const ValueKey('mobile_filter_back_btn')));
        await tester.pump(const Duration(milliseconds: 50));
        expect(find.byKey(const ValueKey('photo_studio_mobile_step_select')), findsOneWidget);
      },
    );
  });

  group('OD-130 Photo Studio desktop 3-column workbench (>= 768 px)', () {
    testWidgets(
      'renders all 3 columns, split comparison toggle, 5 algorithm cards with live thumbnails, overlay toggle, and send/preset CTAs',
      (tester) async {
        PhotoStudioSendRequest? capturedSend;
        PhotoStudioSavePresetRequest? capturedPreset;
        var importTapped = false;
        var browseTapped = false;

        final controller = PhotoStudioController(
          debounce: Duration.zero,
          autoLoadInitialSample: false,
          imageDecoder: _testRgbaDecoder,
          onImportPhoto: () => importTapped = true,
          onBrowseGallery: () => browseTapped = true,
          onSendToTag: (req) async {
            capturedSend = req;
            return PhotoStudioSendResult(
              summaryMessage: 'Dispatched ${req.algorithm} via BLE',
            );
          },
          onSavePreset: (req) async {
            capturedPreset = req;
          },
        );
        addTearDown(controller.dispose);
        await tester.runAsync(
          () => controller.selectSampleAsset(controller.sampleAssets.first.id),
        );

        await tester.binding.setSurfaceSize(const Size(1360, 900));
        addTearDown(() => tester.binding.setSurfaceSize(null));

        await tester.pumpWidget(
          _wrapStudio(
            PhotoStudioWorkbench(
              controller: controller,
              preferFallbackPreview: true,
            ),
            size: const Size(1360, 900),
          ),
        );
        await tester.pumpAndSettle();

        // All 3 columns are mounted.
        expect(find.byKey(const ValueKey('photo_studio_desktop_workbench')), findsOneWidget);
        expect(find.byKey(const ValueKey('desktop_left_column')), findsOneWidget);
        expect(find.byKey(const ValueKey('desktop_center_column')), findsOneWidget);
        expect(find.byKey(const ValueKey('desktop_right_column')), findsOneWidget);

        // Left column controls.
        await tester.tap(find.byKey(const ValueKey('desktop_import_photo_btn')));
        await tester.tap(find.byKey(const ValueKey('desktop_browse_gallery_btn')));
        await tester.pump();
        expect(importTapped, isTrue);
        expect(browseTapped, isTrue);

        await tester.tap(find.byKey(const ValueKey('desktop_rot_cw_btn')));
        await tester.pumpAndSettle();
        expect(controller.smartCrop.transform.rotationDeg, closeTo(90.0, 0.1));

        await tester.tap(find.byKey(const ValueKey('desktop_straighten_btn')));
        await tester.pumpAndSettle();
        expect(controller.smartCrop.transform.rotationDeg, closeTo(0.0, 0.1));

        expect(find.byKey(const ValueKey('desktop_contrast_slider')), findsOneWidget);
        expect(find.byKey(const ValueKey('desktop_gamma_slider')), findsOneWidget);
        expect(find.byKey(const ValueKey('desktop_shadow_boost_slider')), findsOneWidget);
        expect(find.byKey(const ValueKey('desktop_black_clip_slider')), findsOneWidget);
        expect(find.byKey(const ValueKey('desktop_red_accent_slider')), findsOneWidget);

        // Center column: starts with PhysicalEpaperPreview (OD-47), toggles to SplitCurtainViewport (OD-48).
        expect(find.byKey(const ValueKey('desktop_physical_epaper_canvas')), findsOneWidget);
        expect(find.byType(SplitCurtainViewport), findsNothing);

        await tester.tap(find.byKey(const ValueKey('desktop_split_comparison_switch')));
        await tester.pumpAndSettle();
        expect(controller.loupe.splitComparisonEnabled, isTrue);
        expect(find.byType(SplitCurtainViewport), findsOneWidget);

        // Right column: wait for real Rust thumbnail renders to finish, then verify all 5.
        await tester.runAsync(
          () => Future<void>.delayed(const Duration(milliseconds: 300)),
        );
        await tester.pump(const Duration(milliseconds: 50));
        for (final spec in kPhotoStudioAlgorithmCards) {
          expect(find.byKey(ValueKey('algo_card_${spec.id}')), findsOneWidget);
          expect(controller.algorithmThumbnail(spec.id), isNotNull);
        }

        // Select Atkinson (High Contrast) card and verify metadata strip updates.
        await tester.tap(find.byKey(const ValueKey('algo_card_atkinson')));
        await tester.pump(const Duration(milliseconds: 50));
        expect(controller.selectedAlgorithm, 'atkinson');
        expect(find.textContaining('Dither: Atkinson'), findsOneWidget);

        // Toggle overlay header & collapse section.
        await tester.ensureVisible(
          find.byKey(const ValueKey('desktop_overlay_header_switch')),
        );
        await tester.tap(find.byKey(const ValueKey('desktop_overlay_header_switch')));
        await tester.pump(const Duration(milliseconds: 50));
        expect(controller.overlayHeaderEnabled, isTrue);

        // Sticky footer: Send to Connected Tag (BLE) & Save Preset.
        expect(
          find.text('Ready to update Living Room Desk · 88% Battery'),
          findsOneWidget,
        );
        await tester.tap(find.byKey(const ValueKey('desktop_send_ble_cta')));
        await tester.pump(const Duration(milliseconds: 50));
        expect(capturedSend, isNotNull);
        expect(capturedSend!.algorithm, 'atkinson');
        expect(capturedSend!.overlayHeaderEnabled, isTrue);
        expect(find.text('Dispatched atkinson via BLE'), findsOneWidget);

        await tester.tap(find.byKey(const ValueKey('desktop_save_preset_cta')));
        await tester.pump(const Duration(milliseconds: 50));
        expect(capturedPreset, isNotNull);
        expect(capturedPreset!.algorithm, 'atkinson');
        expect(capturedPreset!.presetName, 'Family Red-Black');
      },
    );

    testWidgets('renders cleanly at exact 768 px desktop breakpoint without overflow', (
      tester,
    ) async {
      final controller = PhotoStudioController(
        debounce: Duration.zero,
        imageDecoder: _testRgbaDecoder,
      );
      addTearDown(controller.dispose);

      await tester.binding.setSurfaceSize(const Size(768, 820));
      addTearDown(() => tester.binding.setSurfaceSize(null));

      await tester.pumpWidget(
        _wrapStudio(
          PhotoStudioWorkbench(
            controller: controller,
            preferFallbackPreview: true,
          ),
          size: const Size(768, 820),
        ),
      );
      await tester.pumpAndSettle();

      expect(find.byKey(const ValueKey('photo_studio_desktop_workbench')), findsOneWidget);
      expect(tester.takeException(), isNull);
    });
  });

  group('OD-130 50 ms debounce and stale render cancellation', () {
    test('rapid slider burst coalesces via 50 ms debounce into one loupe render', () async {
      var renderCount = 0;
      final controller = PhotoStudioController(
        debounce: const Duration(milliseconds: 50),
        imageDecoder: _testRgbaDecoder,
        autoLoadInitialSample: false,
        renderRgba: (req) async {
          renderCount += 1;
          return _solidResponse(req, 180, 90, 60);
        },
      );
      addTearDown(controller.dispose);

      // Load initial source directly into loupe for deterministic render count.
      await controller.loupe.setSourceRgba(
        Uint8List(16 * 12 * 4),
        width: 16,
        height: 12,
        colorSchemeWire: 1,
      );
      final baseline = renderCount;

      // Rapidly fire 5 slider adjustments inside < 10 ms.
      unawaited(controller.setContrastPct(55));
      unawaited(controller.setContrastPct(62));
      unawaited(controller.setContrastPct(70));
      unawaited(controller.setContrastPct(78));
      unawaited(controller.setContrastPct(85));

      // Before 50 ms elapses, no debounced render has been dispatched.
      await Future<void>.delayed(const Duration(milliseconds: 15));
      expect(renderCount, baseline);

      // After 50 ms debounce window, exactly 1 coalesced render dispatches.
      await Future<void>.delayed(const Duration(milliseconds: 65));
      expect(renderCount, baseline + 1);
      expect(controller.adjustments.contrastPct, 85);
    });

    test('rapid radial dial burst coalesces via 50 ms debounce', () async {
      final controller = PhotoStudioController(
        debounce: const Duration(milliseconds: 50),
        imageDecoder: _testRgbaDecoder,
        autoLoadInitialSample: false,
      );
      addTearDown(controller.dispose);

      controller.setRadialRotationDebounced(12.0);
      controller.setRadialRotationDebounced(24.5);
      controller.setRadialRotationDebounced(37.0);
      controller.setRadialRotationDebounced(-42.5);

      // Immediate UI readout reflects latest drag angle while SmartCrop waits.
      expect(controller.displayedRotationDeg, closeTo(-42.5, 0.01));
      expect(controller.smartCrop.transform.rotationDeg, closeTo(0.0, 0.01));

      await Future<void>.delayed(const Duration(milliseconds: 80));
      expect(controller.smartCrop.transform.rotationDeg, closeTo(-42.5, 0.01));
    });

    test('out-of-order stale render responses are dropped without overwriting newer frame', () async {
      final pending = <BigInt, Completer<frb.PreviewResponse>>{};
      final requests = <BigInt, frb.PreviewRequest>{};

      final controller = PhotoStudioController(
        debounce: Duration.zero,
        imageDecoder: _testRgbaDecoder,
        autoLoadInitialSample: false,
        renderRgba: (req) {
          final c = Completer<frb.PreviewResponse>();
          pending[req.generation] = c;
          requests[req.generation] = req;
          return c.future;
        },
      );
      addTearDown(controller.dispose);

      // Start gen 1 (initial source) and gen 2 (algorithm change) in flight concurrently.
      final f1 = controller.loupe.setSourceRgba(
        Uint8List(16 * 12 * 4),
        width: 16,
        height: 12,
        colorSchemeWire: 1,
      );
      final gen1 = controller.loupe.generation;

      final f2 = controller.setAlgorithm('atkinson');
      final gen2 = controller.loupe.generation;
      expect(gen2, greaterThan(gen1));

      // Complete newer gen2 FIRST, then older gen1 LATE.
      pending[gen2]!.complete(_solidResponse(requests[gen2]!, 200, 40, 40));
      await f2;
      expect(controller.loupe.appliedGeneration, gen2);

      pending[gen1]!.complete(_solidResponse(requests[gen1]!, 10, 10, 10));
      await f1;

      // Stale gen1 must be dropped; gen2 stays applied.
      expect(controller.loupe.appliedGeneration, gen2);
      expect(controller.loupe.staleResponsesDropped, greaterThanOrEqualTo(1));
    });

    testWidgets('send CTA error surfaces cleanly and resets isSending', (
      tester,
    ) async {
      final controller = PhotoStudioController(
        debounce: Duration.zero,
        imageDecoder: _testRgbaDecoder,
        onSendToTag: (_) async {
          throw StateError('Tag disconnected');
        },
      );
      addTearDown(controller.dispose);

      await tester.binding.setSurfaceSize(const Size(1360, 900));
      addTearDown(() => tester.binding.setSurfaceSize(null));

      await tester.pumpWidget(
        _wrapStudio(
          PhotoStudioWorkbench(
            controller: controller,
            preferFallbackPreview: true,
          ),
          size: const Size(1360, 900),
        ),
      );
      await tester.pumpAndSettle();

      await tester.tap(find.byKey(const ValueKey('desktop_send_ble_cta')));
      await tester.pumpAndSettle();

      expect(controller.isSending, isFalse);
      expect(controller.sendError, contains('Tag disconnected'));
      expect(find.textContaining('Tag disconnected'), findsOneWidget);
    });

    testWidgets('PhotoStudioScreen owns and disposes default controller cleanly', (
      tester,
    ) async {
      await tester.pumpWidget(
        _wrapStudio(
          const PhotoStudioScreen(preferFallbackPreview: true),
          size: const Size(412, 892),
        ),
      );
      await tester.pump(const Duration(milliseconds: 80));
      expect(find.byType(PhotoStudioWorkbench), findsOneWidget);

      // Unmount and verify clean disposal with no pending timers.
      await tester.pumpWidget(const SizedBox.shrink());
      await tester.pumpAndSettle();
      expect(tester.takeException(), isNull);
    });
  });
}
