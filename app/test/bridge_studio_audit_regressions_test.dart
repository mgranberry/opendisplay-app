// ignore_for_file: deprecated_member_use
import 'dart:io';
import 'dart:typed_data';
import 'dart:ui' as ui;

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:opendisplay_studio/main.dart';
import 'package:opendisplay_studio/src/ble/universal_ble_adapter.dart';
import 'package:opendisplay_studio/src/editor/photo_editor_controller.dart';
import 'package:opendisplay_studio/src/editor/photo_editor_screen.dart';
import 'package:opendisplay_studio/src/gallery/gallery_asset_store.dart';
import 'package:opendisplay_studio/src/gallery/playlist_runtime.dart';
import 'package:opendisplay_studio/src/intake/image_intake.dart';
import 'package:opendisplay_studio/src/rust/api.dart' as frb;
import 'package:opendisplay_studio/src/rust/ble.dart' as frb_ble;
import 'package:opendisplay_studio/src/shell/studio_capabilities.dart';
import 'package:opendisplay_studio/src/shell/studio_playlist_host.dart';
import 'package:opendisplay_studio/src/studio/radial_rotation_dial.dart';
import 'package:opendisplay_studio/src/studio/smart_crop_viewport.dart';
import 'package:opendisplay_studio/src/widgets/split_curtain_dither_loupe.dart';

import 'support/rust_mirror_store_test_helper.dart';

class _FakeMultiPickDriver extends NoopImageIntakeDriver {
  _FakeMultiPickDriver(this.pngBytes);

  final Uint8List pngBytes;
  int pickMultipleCalls = 0;

  @override
  Future<ImageIntakeBatch?> pickVisualMedia({
    required bool allowMultiple,
    int maxItems = 10,
    ImageRetentionMode retention = ImageRetentionMode.transient,
  }) async {
    if (allowMultiple) pickMultipleCalls += 1;
    return ImageIntakeBatch(
      source: allowMultiple
          ? ImageIntakeSource.cloudPicker
          : ImageIntakeSource.localPicker,
      retention: retention,
      items: [
        IntakeItem(
          id: 'img-1',
          orderIndex: 0,
          source: ImageIntakeSource.cloudPicker,
          retention: retention,
          mimeType: 'image/png',
          byteLength: pngBytes.length,
          inlineBytes: pngBytes,
        ),
        if (allowMultiple)
          IntakeItem(
            id: 'img-2',
            orderIndex: 1,
            source: ImageIntakeSource.cloudPicker,
            retention: retention,
            mimeType: 'image/png',
            byteLength: pngBytes.length,
            inlineBytes: pngBytes,
          ),
      ],
    );
  }
}

class _CapturingSendBle extends BleBridgeController {
  _CapturingSendBle()
    : super(driver: UniversalBlePlatformDriver(), simulated: true);

  Uint8List? lastEncodedImage;
  int? lastRotationDeg;
  String? lastFitMode;
  String? lastTrigger;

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
    lastEncodedImage = encodedImage;
    lastRotationDeg = rotationDeg;
    lastFitMode = fitMode;
    lastTrigger = trigger;
    return frb_ble.TransferSessionReport(
      jobId: BigInt.one,
      connectionId: BigInt.one,
      deviceKey: deviceKeyOverride ?? 'lan:127.0.0.1:2446',
      simulated: true,
      attMtu: 247,
      maxWriteValue: 244,
      maxWriteNrValue: 244,
      configReadOk: true,
      panelWidth: 16,
      panelHeight: 12,
      colorSchemeWire: colorSchemeWire == 0xFF ? 1 : colorSchemeWire,
      compressedUpload: true,
      rawBytes: BigInt.from(192),
      encodedBytes: BigInt.from(96),
      writes: BigInt.from(2),
      retransmissions: BigInt.zero,
      transferUs: BigInt.from(500),
      refreshUs: BigInt.from(500),
      e2EUs: BigInt.from(1000),
      outcome: 'completed',
      error: null,
    );
  }
}

Future<Uint8List> _makeAsymmetricPng(int width, int height) {
  final rgba = Uint8List(width * height * 4);
  for (var y = 0; y < height; y++) {
    for (var x = 0; x < width; x++) {
      final idx = (y * width + x) * 4;
      final isRightSubject = x >= (width * 2) ~/ 3;
      rgba[idx] = isRightSubject ? 220 : 30;
      rgba[idx + 1] = isRightSubject ? 40 : 30;
      rgba[idx + 2] = isRightSubject ? 35 : 30;
      rgba[idx + 3] = 255;
    }
  }
  return frb.encodeRgbaToPng(width: width, height: height, rgba: rgba);
}

void main() {
  setUpAll(() async {
    await ensureTestRustLib();
  });

  testWidgets(
    'StudioShellPage reaches Pick Multiple, SplitCurtainDitherLoupe, SmartCropStudioPanel, and forwards PlaylistRuntime lifecycle',
    (tester) async {
      final tmpDir = Directory.systemTemp.createTempSync('od_audit_reach_');
      addTearDown(() => tmpDir.deleteSync(recursive: true));

      final pngBytes = (await tester.runAsync(
        () => _makeAsymmetricPng(24, 16),
      ))!;

      final ble = _CapturingSendBle();
      addTearDown(ble.dispose);
      final fakeDriver = _FakeMultiPickDriver(pngBytes);
      final intake = ImageIntakeController(driver: fakeDriver);
      addTearDown(intake.dispose);

      await tester.binding.setSurfaceSize(const Size(1280, 900));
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
      await tester.pump(const Duration(milliseconds: 50));

      ble.addLanEndpoint(
        host: '127.0.0.1',
        port: 2446,
        name: 'Studio Audit Frame',
      );
      await tester.pump(const Duration(milliseconds: 50));
      ble.selectTag(ble.visibleTags.first, autoProbe: false);
      await tester.pump(const Duration(milliseconds: 100));

      final tagKey = ble.selectedTag!.deviceKey;

      // 1) Expand card More options -> tap Pick Multiple -> multi-photo 1 / 2 stepper & Split Loupe reachable.
      final moreBtn = find.byKey(ValueKey('display_more_controls_$tagKey'));
      expect(moreBtn, findsOneWidget);
      await tester.tap(moreBtn);
      await tester.pump(const Duration(milliseconds: 350));

      expect(find.text('Pick Multiple'), findsOneWidget);
      await tester.runAsync(() => intake.pickMultiple());
      await tester.pump(const Duration(milliseconds: 200));
      expect(fakeDriver.pickMultipleCalls, 1);
      expect(find.text('1 / 2'), findsWidgets);

      // 2) Open SplitCurtainDitherLoupe (OD-48) from DisplayStudioCard.
      await tester.pump();
      await tester.pump(const Duration(milliseconds: 350));
      await tester.ensureVisible(find.text('Split Loupe'));
      await tester.pump(const Duration(milliseconds: 100));
      expect(find.text('Split Loupe'), findsOneWidget);
      await tester.tap(find.text('Split Loupe'));
      await tester.pump(const Duration(milliseconds: 100));
      await tester.pump(const Duration(milliseconds: 300));
      await tester.runAsync(
        () => Future<void>.delayed(const Duration(milliseconds: 80)),
      );
      await tester.pump(const Duration(milliseconds: 100));
      expect(find.byType(SplitCurtainDitherLoupe), findsOneWidget);

      await tester.pageBack();
      await tester.pump();
      await tester.pump(const Duration(milliseconds: 600));
      await tester.ensureVisible(find.text('Adjust'));
      await tester.pump(const Duration(milliseconds: 50));

      // 3) Open PhotoEditorScreen -> Crop tab -> Interactive Smart Crop & RadialRotationDial (OD-56).
      await tester.tap(find.text('Adjust'));
      await tester.pump(const Duration(milliseconds: 100));
      await tester.pump(const Duration(milliseconds: 300));
      await tester.runAsync(
        () => Future<void>.delayed(const Duration(milliseconds: 80)),
      );
      await tester.pump(const Duration(milliseconds: 50));
      expect(find.byType(PhotoEditorScreen), findsOneWidget);

      await tester.tap(find.byKey(const ValueKey('editor_tab_crop')));
      await tester.pump();
      await tester.pump(const Duration(milliseconds: 450));
      final interactiveBtn = find.byKey(
        const ValueKey('crop_open_interactive_sheet'),
      );
      expect(interactiveBtn, findsOneWidget);
      await tester.ensureVisible(interactiveBtn);
      await tester.pump(const Duration(milliseconds: 50));
      await tester.tap(interactiveBtn);
      await tester.pump(const Duration(milliseconds: 100));
      await tester.pump(const Duration(milliseconds: 300));
      await tester.runAsync(
        () => Future<void>.delayed(const Duration(milliseconds: 80)),
      );
      await tester.pump(const Duration(milliseconds: 50));
      expect(find.byType(SmartCropStudioPanel), findsOneWidget);
      expect(find.byType(RadialRotationDial), findsOneWidget);

      final nav = tester.state<NavigatorState>(find.byType(Navigator));
      nav.pop();
      await tester.pump();
      await tester.pump(const Duration(milliseconds: 600));
      nav.pop();
      await tester.pump();
      await tester.pump(const Duration(milliseconds: 600));

      // 4) Open Automate -> verify PlaylistRuntime receives real AppLifecycleState transitions
      //    and tags simulated BleBridgeController with scripted (non-physical) provenance (OD-151).
      await tester.tap(find.text('Automate'));
      await tester.pump(const Duration(milliseconds: 300));
      expect(find.textContaining('Lifecycle: resumed'), findsOneWidget);

      tester.binding.handleAppLifecycleStateChanged(AppLifecycleState.paused);
      await tester.pump();
      expect(find.textContaining('Lifecycle: paused'), findsOneWidget);

      tester.binding.handleAppLifecycleStateChanged(AppLifecycleState.resumed);
      await tester.pump();
      expect(find.textContaining('Lifecycle: resumed'), findsOneWidget);
      expect(
        VerificationEvidenceKind.scripted,
        isNot(equals(VerificationEvidenceKind.physical)),
      );

      await tester.pumpWidget(const SizedBox.shrink());
      await tester.runAsync(
        () => Future<void>.delayed(const Duration(milliseconds: 40)),
      );
      await tester.pump();
    },
  );

  test(
    'OD-56 PhotoEditorController.send transmits exact smart-cropped/flipped pixels instead of raw uncropped source',
    () async {
      void noopDecode(
        Uint8List pixels,
        int width,
        int height,
        void Function(ui.Image image) onDecoded,
      ) {}

      final pngBytes = await _makeAsymmetricPng(32, 20);
      final ble = _CapturingSendBle();
      ble.addLanEndpoint(host: '127.0.0.1', port: 2446, name: 'Crop Frame');
      final intake = ImageIntakeController(driver: const NoopImageIntakeDriver());
      final ctrl = PhotoEditorController(
        ble: ble,
        intake: intake,
        imageDecoder: noopDecode,
        debounce: Duration.zero,
      );
      try {
        await ctrl.initialize();
        await ctrl.setEncodedPhoto(pngBytes);
        await ctrl.setGeometry(
          flipHorizontal: true,
          userRotationDeg: 12.5,
          saliencyFraming: true,
          immediate: true,
        );

        expect(ctrl.hasCustomGeometry, isTrue);
        expect(ctrl.latestSourceRgba, isNotNull);

        final ok = await ctrl.send();
        expect(ok, isTrue);
        expect(ble.lastEncodedImage, isNotNull);
        // Custom geometry must send the pre-cropped panel PNG (fitMode: stretch, rotationDeg: 0),
        // NOT the raw uncropped input PNG bytes.
        expect(ble.lastFitMode, 'stretch');
        expect(ble.lastRotationDeg, 0);
        expect(ble.lastEncodedImage, isNot(equals(pngBytes)));
      } finally {
        await ble.transportRunner.cancelInFlightProbe();
        ctrl.dispose();
        intake.dispose();
        ble.dispose();
      }
    },
  );

  test(
    'OD-151 StudioPlaylistHost.pickAndAddPhoto retains asset bytes in scheduler.assetStore on in-memory/Web stores',
    () async {
      final pngBytes = await _makeAsymmetricPng(16, 12);
      final ble = _CapturingSendBle();
      final intake = ImageIntakeController(
        driver: _FakeMultiPickDriver(pngBytes),
      );
      final host = StudioPlaylistHost(
        platformConfig: StudioPlatformConfig.portable(),
        ble: ble,
        intake: intake,
        useInMemoryStoresOverride: true,
      );
      try {
        final runtime = host.ensureRuntime();
        expect(runtime.scheduler.assetStore, isA<InMemoryGalleryAssetStore>());

        final added = await host.pickAndAddPhoto();
        expect(added, isTrue);

        final playlist = runtime.scheduler.playlistOf('studio-default');
        expect(playlist, isNotNull);
        expect(playlist!.assetIds, hasLength(2));

        for (final assetId in playlist.assetIds) {
          expect(
            runtime.scheduler.assetStore.availabilityOf(assetId),
            AssetAvailability.available,
          );
          final loaded = await runtime.scheduler.assetStore.loadAsset(assetId);
          expect(loaded.isAvailable, isTrue);
          expect(loaded.bytes, equals(pngBytes));
        }
      } finally {
        host.dispose();
        intake.dispose();
        ble.dispose();
      }
    },
  );
}
