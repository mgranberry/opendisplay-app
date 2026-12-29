// ignore_for_file: deprecated_member_use
import 'dart:async';
import 'dart:io';
import 'dart:typed_data';
import 'dart:ui' as ui;

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:opendisplay_studio/main.dart';
import 'package:opendisplay_studio/src/ble/remembered_device_store.dart';
import 'package:opendisplay_studio/src/ble/universal_ble_adapter.dart';
import 'package:opendisplay_studio/src/editor/photo_editor_controller.dart';
import 'package:opendisplay_studio/src/editor/photo_editor_screen.dart';
import 'package:opendisplay_studio/src/intake/image_intake.dart';
import 'package:opendisplay_studio/src/platform/studio_platform_config.dart';
import 'package:opendisplay_studio/src/rust/api.dart' as frb;
import 'package:opendisplay_studio/src/rust/ble.dart' as frb_ble;
import 'package:opendisplay_studio/src/shell/studio_capabilities.dart';
import 'package:opendisplay_studio/src/studio/radial_rotation_dial.dart';
import 'package:opendisplay_studio/src/widgets/physical_epaper_preview.dart';

import 'support/rust_mirror_store_test_helper.dart';

Future<Uint8List> _makeGradientPng(int width, int height, {int variant = 0}) {
  final rgba = Uint8List(width * height * 4);
  for (var y = 0; y < height; y++) {
    for (var x = 0; x < width; x++) {
      final idx = (y * width + x) * 4;
      rgba[idx] = ((x * 255) ~/ width + variant * 40) & 0xFF;
      rgba[idx + 1] = ((y * 255) ~/ height) & 0xFF;
      rgba[idx + 2] = (((x + y) * 180) ~/ (width + height)) & 0xFF;
      rgba[idx + 3] = 255;
    }
  }
  return frb.encodeRgbaToPng(width: width, height: height, rgba: rgba);
}

class _GalleryStubIntakeDriver extends NoopImageIntakeDriver {
  _GalleryStubIntakeDriver(this._items);

  final List<Uint8List> _items;

  @override
  Future<ImageIntakeBatch?> pickVisualMedia({
    required bool allowMultiple,
    int maxItems = 10,
    ImageRetentionMode retention = ImageRetentionMode.transient,
  }) async {
    final chosen = allowMultiple ? _items : [_items.first];
    return ImageIntakeBatch(
      source: ImageIntakeSource.localPicker,
      retention: retention,
      items: [
        for (var i = 0; i < chosen.length; i++)
          IntakeItem(
            id: 'gallery-$i',
            orderIndex: i,
            source: ImageIntakeSource.localPicker,
            retention: retention,
            mimeType: 'image/png',
            byteLength: chosen[i].length,
            inlineBytes: chosen[i],
          ),
      ],
    );
  }
}

class _RecordingStudioBle extends BleBridgeController {
  _RecordingStudioBle()
    : super(
        driver: UniversalBlePlatformDriver(),
        registryStore: SessionOnlyDeviceStore(),
        simulated: true,
      );

  String? lastDeviceKey;
  String? lastAlgorithm;
  int? lastColorSchemeWire;
  int? lastRotationDeg;
  String? lastFitMode;
  double? lastContrast;

  @override
  Future<frb_ble.ProbedDisplayConfig?> probeTagByKey(
    String deviceKey, {
    bool force = false,
    TransportRoutePreference routePreference = TransportRoutePreference.auto,
  }) async => null;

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
    lastDeviceKey = deviceKeyOverride;
    lastAlgorithm = algorithm;
    lastColorSchemeWire = colorSchemeWire;
    lastRotationDeg = rotationDeg;
    lastFitMode = fitMode;
    lastContrast = contrast;
    return frb_ble.TransferSessionReport(
      jobId: BigInt.one,
      connectionId: BigInt.one,
      deviceKey: deviceKeyOverride ?? 'lan:127.0.0.1:2446',
      simulated: true,
      attMtu: 247,
      maxWriteValue: 244,
      maxWriteNrValue: 244,
      configReadOk: true,
      panelWidth: 400,
      panelHeight: 300,
      colorSchemeWire: colorSchemeWire == 0xFF ? 1 : colorSchemeWire,
      compressedUpload: true,
      rawBytes: BigInt.from(30000),
      encodedBytes: BigInt.from(12000),
      writes: BigInt.from(8),
      retransmissions: BigInt.zero,
      transferUs: BigInt.from(4000),
      refreshUs: BigInt.from(2000),
      e2EUs: BigInt.from(6000),
      outcome: 'completed',
      error: null,
    );
  }
}

Future<void> _flushNativeAsync(WidgetTester tester, {int steps = 4}) async {
  for (var i = 0; i < steps; i++) {
    await tester.runAsync(
      () => Future<void>.delayed(const Duration(milliseconds: 50)),
    );
    await tester.pump(const Duration(milliseconds: 30));
  }
}

void main() {
  setUpAll(() async {
    await ensureTestRustLib();
    final tmpVault = Directory.systemTemp.createTempSync('od130_vault_');
    await frb.fleetVaultInit(storePath: '${tmpVault.path}/vault.db');
  });

  testWidgets(
    'OD-130 Mobile (390x844 < 768px) 2-step flow is reachable from main.dart '
    'and exercises Select & Rotate -> E-Paper Filter -> Send to Tag',
    (tester) async {
      final tmpDir = Directory.systemTemp.createTempSync('od130_mobile_');
      addTearDown(() => tmpDir.deleteSync(recursive: true));

      final photoA = (await tester.runAsync(
        () => _makeGradientPng(32, 24, variant: 0),
      ))!;
      final photoB = (await tester.runAsync(
        () => _makeGradientPng(32, 24, variant: 2),
      ))!;
      final ble = _RecordingStudioBle();
      final intake = ImageIntakeController(
        driver: _GalleryStubIntakeDriver([photoA, photoB]),
      );
      addTearDown(ble.dispose);
      addTearDown(intake.dispose);

      await tester.binding.setSurfaceSize(const Size(390, 844));
      addTearDown(() => tester.binding.setSurfaceSize(null));

      await tester.pumpWidget(
        OpenDisplayStudioApp(
          platformConfig: StudioPlatformConfig.portable(
            playlistStatePath: '${tmpDir.path}/playlist_schedule_v1.json',
          ),
          capabilities: const StudioCapabilities(
            galleryInput: true,
            notificationMirror: false,
            widgetMirror: false,
            quickSend: false,
          ),
          bleController: ble,
          intakeController: intake,
          autoDiscoverOnBoot: false,
        ),
      );
      await tester.pumpAndSettle();

      // 1) Even with zero nearby tags, `Open Photo Studio` is reachable from StudioScreen!
      final openOfflineBtn = find.byKey(
        const ValueKey('studio_open_offline_editor_button'),
      );
      expect(openOfflineBtn, findsOneWidget);

      // Register a live display and open PhotoEditorScreen via `Adjust` at 390x844.
      ble.addLanEndpoint(
        host: '127.0.0.1',
        port: 2446,
        name: 'Living Room BWR',
      );
      await tester.pump(const Duration(milliseconds: 80));
      ble.selectTag(ble.visibleTags.first, autoProbe: false);
      await tester.pump(const Duration(milliseconds: 80));

      await tester.tap(find.text('Adjust'));
      await tester.pump(const Duration(milliseconds: 100));
      await tester.pump(const Duration(milliseconds: 500));
      await _flushNativeAsync(tester, steps: 2);
      await tester.runAsync(
        () => Future<void>.delayed(const Duration(milliseconds: 60)),
      );
      await tester.pump(const Duration(milliseconds: 60));

      expect(find.byType(PhotoEditorScreen), findsOneWidget);
      expect(
        find.byKey(const ValueKey('photo_studio_mobile_flow')),
        findsOneWidget,
      );
      expect(
        find.byKey(const ValueKey('photo_studio_desktop_workbench')),
        findsNothing,
      );

      // Single-flow Photo Studio lands immediately on the pinned E-Paper hero
      // stage with quick Rotate / Fit / Auto Frame / Tune actions & Send CTA.
      expect(
        find.byKey(const ValueKey('mobile_hero_preview_card')),
        findsOneWidget,
      );
      expect(find.byKey(const ValueKey('crop_rotate_90')), findsOneWidget);
      expect(find.byKey(const ValueKey('crop_fit_contain')), findsOneWidget);
      expect(find.byKey(const ValueKey('editor_tune_toggle')), findsOneWidget);
      expect(find.byKey(const ValueKey('editor_send_button')), findsOneWidget);

      // Pick multiple photos -> filmstrip appears; selecting an item renders PhysicalEpaperPreview via Rust.
      await tester.runAsync(() => intake.pickMultiple());
      await _flushNativeAsync(tester, steps: 2);
      expect(
        find.byKey(const ValueKey('mobile_gallery_show_all')),
        findsOneWidget,
      );
      await tester.ensureVisible(
        find.byKey(const ValueKey('mobile_gallery_item_1')),
      );
      await tester.pump(const Duration(milliseconds: 100));
      await tester.tap(find.byKey(const ValueKey('mobile_gallery_item_1')));
      await _flushNativeAsync(tester, steps: 2);
      expect(find.byType(PhysicalEpaperPreview), findsOneWidget);

      // Quick Rotate 90° and Fit toggle directly from the single-flow bar.
      await tester.tap(find.byKey(const ValueKey('crop_rotate_90')));
      await _flushNativeAsync(tester, steps: 2);
      await tester.tap(find.byKey(const ValueKey('crop_fit_contain')));
      await _flushNativeAsync(tester, steps: 2);

      // Expand Tune -> verify Style controls (Dither Pattern; hardware-mismatching
      // Color Palette override is hidden when a live display is selected!)
      // and Crop tab (RadialRotationDial, Rotate 180°, Crop 4:3).
      final mobileScroll = find
          .descendant(
            of: find.byKey(const ValueKey('mobile_single_flow_scroll')),
            matching: find.byType(Scrollable),
          )
          .first;
      await tester.tap(find.byKey(const ValueKey('editor_tune_toggle')));
      await tester.pump(const Duration(milliseconds: 260));

      expect(
        find.byKey(const ValueKey('mobile_color_palette_pills')),
        findsNothing,
      );
      expect(
        find.byKey(const ValueKey('mobile_dither_pattern_pills')),
        findsOneWidget,
      );

      // Select Dither Pattern `Retro` (`ordered`).
      await tester.scrollUntilVisible(
        find.text('Retro'),
        120,
        scrollable: mobileScroll,
      );
      await tester.ensureVisible(find.text('Retro'));
      await tester.pump(const Duration(milliseconds: 80));
      await tester.tap(find.text('Retro'));
      await _flushNativeAsync(tester, steps: 2);

      // Switch to Crop tab inside Tune to verify RadialRotationDial & 4:3 crop.
      await tester.scrollUntilVisible(
        find.byKey(const ValueKey('editor_tab_crop')),
        -120,
        scrollable: mobileScroll,
      );
      await tester.ensureVisible(
        find.byKey(const ValueKey('editor_tab_crop')),
      );
      await tester.pump(const Duration(milliseconds: 80));
      await tester.tap(find.byKey(const ValueKey('editor_tab_crop')));
      await tester.pump(const Duration(milliseconds: 260));
      expect(find.byType(RadialRotationDial), findsOneWidget);
      expect(find.byKey(const ValueKey('crop_rotate_180')), findsOneWidget);
      expect(find.byKey(const ValueKey('mobile_crop_4x3_button')), findsOneWidget);

      // Tap terracotta Send CTA at the sticky bottom bar.
      await tester.tap(find.byKey(const ValueKey('editor_send_button')));
      await _flushNativeAsync(tester, steps: 3);

      expect(ble.lastDeviceKey, 'lan:127.0.0.1:2446');
      expect(ble.lastAlgorithm, 'ordered'); // Retro
      expect(ble.lastRotationDeg, 90);
      expect(ble.lastFitMode, 'contain');
      expect(tester.takeException(), isNull);
    },
  );

  testWidgets(
    'OD-130 Desktop (1280x800 & exact 768x800 breakpoint) 3-column workbench '
    'renders live Rust algorithm mini-thumbnails, split comparison, overlay, and Save Preset',
    (tester) async {
      final tmpDir = Directory.systemTemp.createTempSync('od130_desktop_');
      addTearDown(() => tmpDir.deleteSync(recursive: true));

      final photo = (await tester.runAsync(
        () => _makeGradientPng(40, 30, variant: 1),
      ))!;
      final ble = _RecordingStudioBle();
      final intake = ImageIntakeController(
        driver: _GalleryStubIntakeDriver([photo]),
      );
      addTearDown(ble.dispose);
      addTearDown(intake.dispose);

      // Mount full OpenDisplayStudioApp at 1280x800 desktop viewport.
      await tester.binding.setSurfaceSize(const Size(1280, 800));
      addTearDown(() => tester.binding.setSurfaceSize(null));

      await tester.pumpWidget(
        OpenDisplayStudioApp(
          platformConfig: StudioPlatformConfig.portable(
            playlistStatePath: '${tmpDir.path}/playlist_schedule_v1.json',
          ),
          capabilities: const StudioCapabilities(
            galleryInput: true,
            notificationMirror: false,
            widgetMirror: false,
            quickSend: false,
          ),
          bleController: ble,
          intakeController: intake,
          autoDiscoverOnBoot: false,
        ),
      );
      await _flushNativeAsync(tester, steps: 2);
      ble.addLanEndpoint(
        host: '127.0.0.1',
        port: 2446,
        name: 'Desk Tag 4.2 BWR',
      );
      await tester.pump(const Duration(milliseconds: 80));
      ble.selectTag(ble.visibleTags.first, autoProbe: false);
      await tester.pump(const Duration(milliseconds: 80));
      //Await full debug Rust preview render deterministically via runAsync.
      await tester.runAsync(() => intake.pickSingle());
      await tester.pump(const Duration(milliseconds: 80));

      await tester.tap(find.text('Adjust'));
      await tester.pump(const Duration(milliseconds: 100));
      await tester.pump(const Duration(milliseconds: 500));
      await tester.runAsync(
        () => Future<void>.delayed(const Duration(milliseconds: 900)),
      );
      await tester.pump(const Duration(milliseconds: 80));

      // Verify 3-column workbench layout is active (not mobile flow).
      expect(
        find.byKey(const ValueKey('photo_studio_desktop_workbench')),
        findsOneWidget,
      );
      expect(find.byKey(const ValueKey('desktop_col_source')), findsOneWidget);
      expect(find.byKey(const ValueKey('desktop_col_preview')), findsOneWidget);
      expect(
        find.byKey(const ValueKey('desktop_col_explorer')),
        findsOneWidget,
      );
      expect(
        find.byKey(const ValueKey('editor_pick_photo_button')),
        findsOneWidget,
      );
      expect(
        find.byKey(const ValueKey('desktop_browse_gallery_button')),
        findsOneWidget,
      );

      // Verify all 5 algorithm explorer cards exist and select Stucki (`stucki`).
      for (final card in kDesktopAlgorithmCards) {
        expect(
          find.byKey(ValueKey('desktop_algo_card_${card.id}')),
          findsOneWidget,
        );
        expect(
          find.byKey(ValueKey('desktop_algo_thumb_${card.id}')),
          findsOneWidget,
        );
      }

      await tester.ensureVisible(
        find.byKey(const ValueKey('desktop_algo_card_stucki')),
      );
      await tester.tap(find.byKey(const ValueKey('desktop_algo_card_stucki')));
      await tester.runAsync(
        () => Future<void>.delayed(const Duration(milliseconds: 500)),
      );
      await tester.pump(const Duration(milliseconds: 80));
      expect(
        find.textContaining('Dither: Stucki'),
        findsOneWidget,
      );

      // Toggle Column 2 `Split Comparison View` switch.
      await tester.tap(find.byKey(const ValueKey('desktop_split_switch')));
      await tester.pump(const Duration(milliseconds: 60));

      // Toggle Column 3 `Overlay Notification Header` switch -> preview badge appears on canvas.
      await tester.ensureVisible(
        find.byKey(const ValueKey('desktop_overlay_header_switch')),
      );
      await tester.tap(
        find.byKey(const ValueKey('desktop_overlay_header_switch')),
      );
      await tester.pump(const Duration(milliseconds: 50));
      expect(
        find.byKey(const ValueKey('desktop_overlay_canvas_badge')),
        findsOneWidget,
      );

      // Click `Save Preset` -> persists `stucki` into real Rust SQLite `app_prefs`!
      await tester.tap(
        find.byKey(const ValueKey('desktop_save_preset_button')),
      );
      // Flush both native FRB round-trips (`getAppPrefs` -> `setAppPrefs`) across FakeAsync.
      for (var step = 0; step < 3; step++) {
        await tester.runAsync(
          () => Future<void>.delayed(const Duration(milliseconds: 60)),
        );
        await tester.pump(const Duration(milliseconds: 30));
      }
      expect(find.textContaining('Saved default preset'), findsOneWidget);
      final savedPrefs = await tester.runAsync(() => frb.getAppPrefs());
      expect(savedPrefs?.defaultDitherMethod, 'stucki');

      // Click `Send to Connected Tag` in sticky footer.
      await tester.tap(find.byKey(const ValueKey('editor_send_button')));
      await _flushNativeAsync(tester, steps: 3);
      expect(ble.lastAlgorithm, 'stucki');

      // Resize down to exact 768x800 desktop breakpoint -> still 3-column with zero overflow!
      await tester.binding.setSurfaceSize(const Size(768, 800));
      await tester.pump(const Duration(milliseconds: 80));
      expect(
        find.byKey(const ValueKey('photo_studio_desktop_workbench')),
        findsOneWidget,
      );
      expect(tester.takeException(), isNull);

      // Resize below breakpoint to 767x800 -> switches cleanly to mobile 2-step flow preserving photo!
      await tester.binding.setSurfaceSize(const Size(767, 800));
      await tester.pump(const Duration(milliseconds: 80));
      expect(
        find.byKey(const ValueKey('photo_studio_mobile_flow')),
        findsOneWidget,
      );
      expect(tester.takeException(), isNull);
    },
  );

  test(
    'OD-130 PhotoEditorController coalesces 50ms slider burst and discards '
    'out-of-order stale Rust render responses while populating all 5 algorithm thumbnails',
    () async {
      void noopDecode(
        Uint8List pixels,
        int width,
        int height,
        void Function(ui.Image image) onDecoded,
      ) {}

      final photo = await _makeGradientPng(32, 24, variant: 3);
      final ble = _RecordingStudioBle();
      final intake = ImageIntakeController(driver: const NoopImageIntakeDriver());

      var fastMainRenderCalls = 0;
      var lastObservedGen = BigInt.zero;
      BigInt? gateOnNextFastCall;
      Completer<frb.PreviewResponse>? activeSlowGate;

      Future<frb.PreviewResponse> controlledRenderEncoded(
        frb.EncodedPreviewRequest req,
      ) async {
        // Distinguish 96x72 mini-thumbnails from full-panel main previews.
        if (req.width == 96 && req.height == 72) {
          return frb.renderPreviewEncoded(req: req);
        }
        lastObservedGen = req.generation;
        if (!(req.refineDithering ?? false)) {
          fastMainRenderCalls += 1;
          if (gateOnNextFastCall != null &&
              req.generation == gateOnNextFastCall &&
              activeSlowGate != null) {
            return activeSlowGate.future;
          }
        }
        return frb.renderPreviewEncoded(req: req);
      }

      final ctrl = PhotoEditorController(
        ble: ble,
        intake: intake,
        renderEncoded: controlledRenderEncoded,
        // Force encoded path (return error from rgba handle path) so we observe
        // exact generation gating on mainRenderCalls.
        renderRgba: (_) => Future<frb.PreviewResponse>.error('force_encoded'),
        imageDecoder: noopDecode,
        debounce: const Duration(milliseconds: 50),
      );

      try {
        await ctrl.initialize();
        await ctrl.setEncodedPhoto(photo);
        await ctrl.waitForPendingThumbnails();
        expect(fastMainRenderCalls, 1);
        for (final card in kDesktopAlgorithmCards) {
          expect(ctrl.hasAlgorithmThumbnail(card.id), isTrue);
        }

        // 1) Burst of 5 slider updates within 10 ms (< 50 ms debounce) must
        //    coalesce into exactly ONE new fast main Rust render call!
        final beforeBurst = fastMainRenderCalls;
        unawaited(ctrl.setTone(contrast: 1.1));
        unawaited(ctrl.setTone(contrast: 1.2));
        unawaited(ctrl.setTone(contrast: 1.3));
        unawaited(ctrl.setTone(contrast: 1.4));
        final lastFuture = ctrl.setTone(contrast: 1.55);
        await lastFuture;
        expect(fastMainRenderCalls - beforeBurst, 1);
        expect(ctrl.contrast, closeTo(1.55, 1e-6));

        // 2) Out-of-order stale response cancellation: hold an older render
        //    gate open while issuing a newer render, then complete the older
        //    one with a distinct fake fingerprint; it MUST be ignored!
        final gatedGen = lastObservedGen + BigInt.one;
        final slowGate = Completer<frb.PreviewResponse>();
        gateOnNextFastCall = gatedGen;
        activeSlowGate = slowGate;

        final slowFuture = ctrl.setTone(contrast: 0.75, immediate: true);
        await Future<void>.delayed(const Duration(milliseconds: 10));
        // Supersede immediately while `gatedGen` is still in flight!
        final newerFuture = ctrl.setTone(contrast: 1.85, immediate: true);

        // Complete the stale older request with a sentinel fingerprint.
        slowGate.complete(
          frb.PreviewResponse(
            generation: gatedGen,
            width: 800,
            height: 480,
            colorSchemeWire: 4,
            paletteId: 'stale_sentinel_palette',
            previewRgba: Uint8List(800 * 480 * 4),
            canonicalPixels: Uint8List(800 * 480),
            fingerprintHex: 'stale_fingerprint_must_be_dropped',
          ),
        );
        await Future.wait([slowFuture, newerFuture]);

        expect(ctrl.paletteId, isNot('stale_sentinel_palette'));
        expect(ctrl.fingerprintHex, isNot('stale_fingerprint_must_be_dropped'));
        expect(ctrl.fingerprintHex, isNotEmpty);
      } finally {
        ctrl.dispose();
        intake.dispose();
        ble.dispose();
      }
    },
  );
}
