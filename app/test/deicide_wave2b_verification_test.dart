// ignore_for_file: deprecated_member_use
import 'dart:io';
import 'dart:typed_data';
import 'dart:ui' as ui;

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:opendisplay_studio/main.dart';
import 'package:opendisplay_studio/src/ble/universal_ble_adapter.dart';
import 'package:opendisplay_studio/src/bridge/studio_bridge.dart';
import 'package:opendisplay_studio/src/fleet/fleet_models.dart';
import 'package:opendisplay_studio/src/fleet/telemetry_charts.dart';
import 'package:opendisplay_studio/src/gallery/playlist_schedule_screen.dart';
import 'package:opendisplay_studio/src/platform/studio_platform_config.dart';
import 'package:opendisplay_studio/src/rust/api.dart' as frb;
import 'package:opendisplay_studio/src/screens/fleet_screen.dart';
import 'package:opendisplay_studio/src/editor/photo_editor_screen.dart';
import 'package:opendisplay_studio/src/widgets/display_badges.dart';
import 'package:opendisplay_studio/src/widgets/dither_loupe_controller.dart';

import 'support/rust_mirror_store_test_helper.dart';

void _noopDecode(
  Uint8List pixels,
  int width,
  int height,
  void Function(ui.Image image) onDecoded,
) {}

void main() {
  setUpAll(() async {
    await ensureTestRustLib();
  });

  group('Shared display_badges & locale-aware temperature formatter', () {
    test(
      'formats Fahrenheit for US/Fahrenheit locales and Celsius elsewhere',
      () {
        expect(prefersFahrenheit(countryCodeOverride: 'US'), isTrue);
        expect(prefersFahrenheit(countryCodeOverride: 'bs'), isTrue);
        expect(prefersFahrenheit(countryCodeOverride: 'DE'), isFalse);
        expect(prefersFahrenheit(countryCodeOverride: 'GB'), isFalse);
        expect(prefersFahrenheit(countryCodeOverride: ''), isFalse);

        expect(formatDeviceTemperature(20, countryCodeOverride: 'US'), '68°F');
        expect(formatDeviceTemperature(0, countryCodeOverride: 'US'), '32°F');
        expect(formatDeviceTemperature(20, countryCodeOverride: 'DE'), '20°C');
        expect(formatDeviceTemperature(20, countryCodeOverride: 'JP'), '20°C');
        expect(formatDeviceTemperature(null, countryCodeOverride: 'US'), '—');

        expect(
          convertTemperatureFromCelsius(25.0, countryCodeOverride: 'US'),
          closeTo(77.0, 1e-6),
        );
        expect(
          convertTemperatureFromCelsius(25.0, countryCodeOverride: 'DE'),
          closeTo(25.0, 1e-6),
        );
        expect(temperatureUnitLabel(countryCodeOverride: 'US'), '°F');
        expect(temperatureUnitLabel(countryCodeOverride: 'FR'), '°C');
      },
    );

    testWidgets('DeviceTelemetryChartsPanel respects US °F vs non-US °C', (
      tester,
    ) async {
      const telemetry = FleetTelemetryState(
        hardwareKey: 'aa:bb:cc:dd:ee:01',
        latestTemperatureC: 20,
        samples: [
          FleetTelemetryPoint(timestampMs: 1000, temperatureC: 20),
          FleetTelemetryPoint(timestampMs: 2000, temperatureC: 25),
        ],
        freshness: TelemetryFreshness.fresh,
      );

      await tester.pumpWidget(
        const MaterialApp(
          home: Scaffold(
            body: DeviceTelemetryChartsPanel(
              telemetry: telemetry,
              countryCodeOverride: 'US',
            ),
          ),
        ),
      );
      expect(find.textContaining('°F'), findsWidgets);
      expect(find.textContaining('77°F'), findsWidgets);

      await tester.pumpWidget(
        const MaterialApp(
          home: Scaffold(
            body: DeviceTelemetryChartsPanel(
              telemetry: telemetry,
              countryCodeOverride: 'DE',
            ),
          ),
        ),
      );
      expect(find.textContaining('°C'), findsWidgets);
      expect(find.textContaining('25°C'), findsWidgets);
    });

    test('colorSchemeLabel & resolveLanRouteBadgeMeta cover all variants', () {
      expect(colorSchemeLabel(0), 'Mono');
      expect(colorSchemeLabel(1), 'BWR');
      expect(colorSchemeLabel(3), 'BWRY');
      expect(colorSchemeLabel(4), 'Spectra 6');
      expect(colorSchemeLabel(7), '7-Color');

      final thread = resolveLanRouteBadgeMeta(
        LanEndpoint.tryParse('fd00::1', 4433, linkClass: LanLinkClass.thread),
      );
      expect(thread.label, 'Thread');

      final wifi = resolveLanRouteBadgeMeta(
        LanEndpoint.tryParse(
          '192.168.1.50',
          4433,
          linkClass: LanLinkClass.wifi,
        ),
      );
      expect(wifi.label, 'Wi-Fi');

      final lan = resolveLanRouteBadgeMeta(
        LanEndpoint.tryParse('192.168.1.51', 4433),
      );
      expect(lan.label, 'LAN');
    });
  });

  group('OD-48 Loupe dbs@75ms, dbsMaxPasses: 2 & Rust sourceHandle cache', () {
    test('reuses Rust sourceHandle on slider edits without re-sending RGBA and falls back if evicted', () async {
      final seenRequests = <frb.PreviewRequest>[];
      var forceEvictOnce = false;

      final ctrl = DitherLoupeController(
        panelWidth: 16,
        panelHeight: 12,
        colorSchemeWire: 1, // BWR (supports DBS)
        refineDelay: const Duration(milliseconds: 75),
        imageDecoder: _noopDecode,
        renderRgba: (req) async {
          seenRequests.add(req);
          if (forceEvictOnce && req.sourceHandle != null && req.rgba.isEmpty) {
            forceEvictOnce = false;
            throw StateError('preview source handle expired');
          }
          return frb.renderPreviewRgba(req: req);
        },
      );
      addTearDown(ctrl.dispose);

      final rgba = syntheticTestRgba(16, 12);
      await ctrl.setSourceRgba(rgba);
      expect(ctrl.cachedSourceHandle, isNotNull);
      expect(seenRequests.length, 1);
      expect(seenRequests.first.rgba.length, 16 * 12 * 4);
      expect(seenRequests.first.refineDithering, isFalse);

      // Slider edit uses zero-copy handle (empty rgba).
      await ctrl.setContrast(1.3);
      expect(seenRequests.length, 2);
      expect(seenRequests.last.rgba, isEmpty);
      expect(seenRequests.last.sourceHandle, ctrl.cachedSourceHandle);

      // Wait for 75ms DBS refine pass and verify dbsMaxPasses == 2.
      await Future<void>.delayed(const Duration(milliseconds: 120));
      expect(seenRequests.length, greaterThanOrEqualTo(3));
      final dbsReq = seenRequests.last;
      expect(dbsReq.refineDithering, isTrue);
      expect(dbsReq.dbsMaxPasses, 2);
      expect(dbsReq.rgba, isEmpty);

      // Simulate eviction: controller retries automatically with full RGBA.
      forceEvictOnce = true;
      await ctrl.setExposure(1.2);
      expect(seenRequests.last.rgba.length, 16 * 12 * 4);
      expect(ctrl.previewError, isNull);
    });
  });

  group(
    'Production reachability from app/lib/main.dart & zero Dart clones',
    () {
      test('deleted Dart clone smart_crop_engine.dart does not exist', () {
        expect(
          File('lib/src/studio/smart_crop_engine.dart').existsSync(),
          isFalse,
        );
      });

      testWidgets(
        'OpenDisplayStudioApp reaches Automate/Playlists, PhotoEditorScreen, and Displays/FleetScreen',
        (tester) async {
          final tmpDir = Directory.systemTemp.createTempSync('od_main_reach_');
          addTearDown(() => tmpDir.deleteSync(recursive: true));

          final ble = BleBridgeController(
            driver: UniversalBlePlatformDriver(),
            simulated: true,
          );
          addTearDown(ble.dispose);
          ble.addLanEndpoint(
            host: '192.168.1.42',
            port: 2446,
            name: 'Living Room Frame',
          );

          await tester.binding.setSurfaceSize(const Size(1280, 900));
          addTearDown(() => tester.binding.setSurfaceSize(null));

          await tester.pumpWidget(
            OpenDisplayStudioApp(
              platformConfig: StudioPlatformConfig.portable(
                playlistStatePath: '${tmpDir.path}/playlist_schedule_v1.json',
              ),
              bleController: ble,
              autoDiscoverOnBoot: false,
            ),
          );
          await tester.pump();

          // 1) Reach PlaylistScheduleScreen via Tab 3 Automate backed by FilePlaylistStateStore.
          await tester.tap(find.text('Automate'));
          await tester.pumpAndSettle();
          expect(find.byType(PlaylistScheduleScreen), findsOneWidget);
          expect(
            File('${tmpDir.path}/playlist_schedule_v1.json').existsSync(),
            isTrue,
          );

          // 2) Return to Studio, add a display, and reach unified PhotoEditorScreen via Adjust.
          await tester.tap(find.text('Studio'));
          await tester.pump(const Duration(milliseconds: 200));
          await tester.runAsync(() async {
            await ble.loadRememberedDevices();
            ble.addLanEndpoint(
              host: '192.168.1.42',
              port: 2446,
              name: 'Living Room Frame',
            );
            await Future<void>.delayed(const Duration(milliseconds: 50));
          });
          await tester.pump(const Duration(milliseconds: 200));
          final adjustBtn = find.text('Adjust');
          expect(adjustBtn, findsOneWidget);
          await tester.tap(adjustBtn);
          await tester.pump(const Duration(milliseconds: 50));
          await tester.pump(const Duration(milliseconds: 300));
          expect(find.byType(PhotoEditorScreen), findsOneWidget);

          // Pop back to Studio.
          await tester.pageBack();
          await tester.pump(const Duration(milliseconds: 600));
          await tester.pump(const Duration(milliseconds: 600));

          // 3) Reach FleetScreen via Displays destination.
          await tester.tap(find.text('Displays'));
          await tester.pump(const Duration(milliseconds: 200));
          expect(find.byType(FleetScreen), findsOneWidget);
        },
      );
    },
  );
}
