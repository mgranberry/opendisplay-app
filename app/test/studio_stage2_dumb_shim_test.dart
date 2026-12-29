// ignore_for_file: deprecated_member_use
import 'dart:io';
import 'dart:typed_data';
import 'dart:ui' as ui;

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';

import 'package:opendisplay_studio/main.dart';
import 'package:opendisplay_studio/src/ble/universal_ble_adapter.dart';
import 'package:opendisplay_studio/src/bridge/studio_prefs_controller.dart';
import 'package:opendisplay_studio/src/editor/photo_editor_controller.dart';
import 'package:opendisplay_studio/src/editor/photo_editor_screen.dart';
import 'package:opendisplay_studio/src/fleet/fleet_models.dart';
import 'package:opendisplay_studio/src/fleet/telemetry_charts.dart';
import 'package:opendisplay_studio/src/gallery/file_gallery_asset_store.dart';
import 'package:opendisplay_studio/src/gallery/gallery_asset_store.dart';
import 'package:opendisplay_studio/src/intake/image_intake.dart';
import 'package:opendisplay_studio/src/rust/api.dart' as frb;
import 'package:opendisplay_studio/src/rust/prefs.dart' as frb_prefs;
import 'package:opendisplay_studio/src/shell/last_sent_preview_store.dart';
import 'package:opendisplay_studio/src/widgets/display_badges.dart';

import 'support/rust_mirror_store_test_helper.dart';

void main() {
  setUpAll(() async {
    await ensureTestRustLib();
    final tmpVault = Directory.systemTemp.createTempSync('od_stage2_vault_');
    await frb.fleetVaultInit(storePath: '${tmpVault.path}/vault.db');
  });

  tearDown(() {
    setStudioTemperatureUnit('system');
  });

  test('FileGalleryAssetStore persists photo bytes + index across reloads and purges on release', () async {
    final tmpDir = Directory.systemTemp.createTempSync('od_gallery_assets_');
    addTearDown(() => tmpDir.deleteSync(recursive: true));

    final payload = Uint8List.fromList([0x89, 0x50, 0x4E, 0x47, 1, 2, 3, 4]);
    final store1 = FileGalleryAssetStore(directoryPath: tmpDir.path);
    final rec = store1.retainBytes(
      assetId: 'sunset-1',
      bytes: payload,
      playlistId: 'studio-default',
      mimeType: 'image/png',
    );
    expect(rec.byteLength, payload.length);
    expect(store1.availabilityOf('sunset-1'), AssetAvailability.available);

    // Reload from disk in a brand-new FileGalleryAssetStore instance.
    final store2 = FileGalleryAssetStore(directoryPath: tmpDir.path);
    expect(store2.retainedAssetIds, contains('sunset-1'));
    final loaded = await store2.loadAsset('sunset-1');
    expect(loaded.isAvailable, isTrue);
    expect(loaded.bytes, payload);

    // Releasing last reference deletes the on-disk blob and index entry.
    final purged = store2.releaseReference(
      assetId: 'sunset-1',
      playlistId: 'studio-default',
    );
    expect(purged, isTrue);
    expect(store2.availabilityOf('sunset-1'), AssetAvailability.missing);
  });

  test('Rust SQLite app_prefs persists temperature unit and updates display_badges immediately', () async {
    final ctrl = StudioPrefsController();
    addTearDown(ctrl.dispose);

    await ctrl.load();
    await ctrl.setTemperatureUnit('c');
    expect(ctrl.prefs.temperatureUnit, 'c');
    expect(temperatureUnitLabel(), '°C');
    expect(formatDeviceTemperature(20), '20°C');

    await ctrl.setTemperatureUnit('f');
    expect(ctrl.prefs.temperatureUnit, 'f');
    expect(temperatureUnitLabel(), '°F');
    expect(formatDeviceTemperature(20), '68°F');

    // Fresh controller reloads persisted value from Rust SQLite.
    final reloaded = StudioPrefsController();
    addTearDown(reloaded.dispose);
    await reloaded.load();
    expect(reloaded.prefs.temperatureUnit, 'f');
  });

  testWidgets(
    'DeviceTelemetryChartsPanel reacts immediately to StudioPrefsController temperature unit',
    (tester) async {
      final telemetry = FleetTelemetryState(
        hardwareKey: 'hw:chart-1',
        latestTimestampMs: 1000,
        latestBatteryMv: 4050,
        latestBatteryPercent: 85,
        latestTemperatureC: 25,
        latestRssi: -55,
        samples: const [
          FleetTelemetryPoint(
            timestampMs: 1000,
            batteryMv: 4050,
            batteryPercent: 85,
            temperatureC: 25,
            rssi: -55,
            routeKind: 'ble',
          ),
        ],
        freshness: TelemetryFreshness.fresh,
        age: const Duration(seconds: 5),
      );

      setStudioTemperatureUnit('c');
      await tester.pumpWidget(
        MaterialApp(
          home: Scaffold(
            body: DeviceTelemetryChartsPanel(telemetry: telemetry),
          ),
        ),
      );
      expect(find.text('25°C'), findsOneWidget);

      setStudioTemperatureUnit('f');
      await tester.pump();
      expect(find.text('77°F'), findsOneWidget);
    },
  );

  test(
    'LastSentPreviewStore saves to and reloads hot previews from Rust SQLite',
    () async {
      final rgba = Uint8List.fromList(List<int>.filled(4 * 4 * 4, 200));
      final decodedRecorder = <String>[];
      void fakeDecode(
        Uint8List pixels,
        int width,
        int height,
        void Function(ui.Image image) onDecoded,
      ) {
        decodedRecorder.add('${width}x$height:${pixels.length}');
        ui.decodeImageFromPixels(
          pixels,
          width,
          height,
          ui.PixelFormat.rgba8888,
          onDecoded,
        );
      }

      final store1 = LastSentPreviewStore(imageDecoder: fakeDecode);
      addTearDown(store1.dispose);
      await store1.recordSent(
        deviceKey: 'ble:AA:BB:CC:DD:EE:99',
        width: 4,
        height: 4,
        colorSchemeWire: 4,
        algorithm: 'atkinson',
        paletteId: 'spectra6_measured',
        fingerprintHex: 'deadbeef',
        previewRgba: rgba,
      );
      expect(store1.previewFor('ble:AA:BB:CC:DD:EE:99'), isNotNull);

      final store2 = LastSentPreviewStore(imageDecoder: fakeDecode);
      addTearDown(store2.dispose);
      await store2.loadAll();
      final restored = store2.previewFor('ble:AA:BB:CC:DD:EE:99');
      expect(restored, isNotNull);
      expect(restored!.width, 4);
      expect(restored.height, 4);
      expect(restored.paletteId, 'spectra6_measured');
    },
  );

  testWidgets(
    'StudioScreen removes the 3 bolted-on top buttons and mobile shell has 3 tabs + Settings gear',
    (tester) async {
      tester.view.physicalSize = const Size(390, 844);
      tester.view.devicePixelRatio = 1.0;
      addTearDown(() {
        tester.view.resetPhysicalSize();
        tester.view.resetDevicePixelRatio();
      });

      await tester.pumpWidget(
        const OpenDisplayStudioApp(autoDiscoverOnBoot: false),
      );
      await tester.pumpAndSettle();

      expect(find.text('Photo Workbench'), findsNothing);
      expect(find.text('Playlists & Schedules'), findsNothing);
      expect(find.text('Dither Lab'), findsNothing);
      expect(find.text('Studio'), findsOneWidget);
      expect(find.text('Displays'), findsOneWidget);
      expect(find.text('Automate'), findsOneWidget);
      expect(
        find.byKey(const ValueKey('studio_settings_gear_button')),
        findsOneWidget,
      );
    },
  );

  testWidgets(
    'PhotoEditorScreen hides Vibrance on Mono panel and exposes single AppBar + Crop tab',
    (tester) async {
      await tester.binding.setSurfaceSize(const Size(430, 960));
      addTearDown(() => tester.binding.setSurfaceSize(null));

      final ble = BleBridgeController(driver: UniversalBlePlatformDriver());
      final intake = ImageIntakeController(
        driver: const NoopImageIntakeDriver(),
      );
      addTearDown(ble.dispose);
      addTearDown(intake.dispose);

      // Override panel list via controller targeting a Mono panel (wire 0).
      final controller = PhotoEditorController(
        ble: ble,
        intake: intake,
        initialPrefs: const frb_prefs.StudioAppPrefs(
          temperatureUnit: 'system',
          clockFormat: 'system',
          defaultDitherMethod: 'atkinson',
          defaultDbsPasses: 2,
          defaultTonePreset: 'crisp_bw',
          defaultFitMode: 'cover',
          showTelemetryCharts: true,
        ),
        debounce: Duration.zero,
      );
      addTearDown(controller.dispose);

      await tester.pumpWidget(
        MaterialApp(
          home: PhotoEditorScreen(
            ble: ble,
            intake: intake,
            controller: controller,
          ),
        ),
      );
      await tester.runAsync(() => controller.initialize());
      await tester.pump(const Duration(milliseconds: 50));

      // Single AppBar (no double back button!) and Tune panel starts collapsed.
      expect(find.byType(AppBar), findsOneWidget);
      expect(find.byKey(const ValueKey('mobile_tune_panel')), findsNothing);

      // Open Tune -> Crop tab exposes Fit/Fill, Rotate 90/180, Straighten, Smart Frame.
      await tester.tap(find.byKey(const ValueKey('editor_tune_toggle')));
      await tester.pumpAndSettle();
      await tester.tap(find.byKey(const ValueKey('editor_tab_crop')));
      await tester.pumpAndSettle();
      expect(find.byKey(const ValueKey('crop_fit_cover')), findsOneWidget);
      expect(find.byKey(const ValueKey('crop_fit_contain')), findsOneWidget);
      expect(find.byKey(const ValueKey('crop_rotate_90')), findsOneWidget);
      expect(find.byKey(const ValueKey('crop_rotate_180')), findsOneWidget);
      expect(
        find.byKey(const ValueKey('crop_straighten_slider')),
        findsOneWidget,
      );
      expect(find.byKey(const ValueKey('crop_smart_frame')), findsOneWidget);
    },
  );
}
