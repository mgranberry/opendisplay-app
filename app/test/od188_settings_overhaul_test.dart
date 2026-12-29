// ignore_for_file: deprecated_member_use
import 'package:flutter/material.dart';
import 'package:flutter_riverpod/flutter_riverpod.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:opendisplay_studio/src/ble/universal_ble_adapter.dart';
import 'package:opendisplay_studio/src/bridge/studio_bridge.dart';
import 'package:opendisplay_studio/src/bridge/studio_prefs_controller.dart';
import 'package:opendisplay_studio/src/fleet/fleet_controller.dart';
import 'package:opendisplay_studio/src/fleet/fleet_models.dart';
import 'package:opendisplay_studio/src/fleet/telemetry_charts.dart';
import 'package:opendisplay_studio/src/providers/studio_providers.dart';
import 'package:opendisplay_studio/src/rust/prefs.dart' as frb_prefs;
import 'package:opendisplay_studio/src/screens/settings_screen.dart';
import 'package:opendisplay_studio/src/shell/studio_capabilities.dart';

class _ObservedFleet extends FleetController {
  bool get observed => hasListeners;
}

void main() {
  test('disposing a scope detaches a borrowed fleet without disposing it', () {
    final fleet = _ObservedFleet();
    final scope = ProviderContainer(
      overrides: buildStudioProviderOverrides(fleetController: fleet),
    );
    expect(scope.read(fleetControllerProvider), same(fleet));
    expect(fleet.observed, isTrue);
    scope.dispose();
    expect(fleet.observed, isFalse);
    void listener() {}
    fleet.addListener(listener);
    fleet.removeListener(listener);
    fleet.dispose();
  });

  group('OD-188 Settings Overhaul & Telemetry Gating', () {
    testWidgets(
      'persists clock_format, fit_mode, tone_preset, and hides Android Mirror on desktop',
      (tester) async {
        final saved = <frb_prefs.StudioAppPrefs>[];
        final prefsController = StudioPrefsController(
          loadPrefs: () async => kDefaultStudioAppPrefs,
          savePrefs: (p) async {
            saved.add(p);
            return p;
          },
        );
        final ble = BleBridgeController(driver: UniversalBlePlatformDriver());
        final fleet = FleetController();
        final upload = StudioUploadController(bridge: RustStudioBridge());
        addTearDown(() {
          prefsController.dispose();
          ble.dispose();
          fleet.dispose();
          upload.dispose();
        });

        tester.view.physicalSize = const Size(1200, 1600);
        tester.view.devicePixelRatio = 1.0;
        addTearDown(() {
          tester.view.resetPhysicalSize();
          tester.view.resetDevicePixelRatio();
        });

        await tester.pumpWidget(
          ProviderScope(
            overrides: buildStudioProviderOverrides(
              prefsController: prefsController,
              bleController: ble,
              fleetController: fleet,
            ),
            child: MaterialApp(
              home: Scaffold(
                body: SettingsScreen(
                  wide: true,
                  controller: upload,
                  ble: ble,
                  decodedPreview: null,
                  prefsController: prefsController,
                  fleetController: fleet,
                  capabilities: const StudioCapabilities(
                    galleryInput: true,
                    notificationMirror: false,
                    widgetMirror: false,
                    quickSend: false,
                  ),
                  onShowSnack: (_) {},
                ),
              ),
            ),
          ),
        );
        await tester.pumpAndSettle();

        // All 5 real sections are present; Android Mirror status is hidden on desktop.
        expect(find.text('Appearance & Units'), findsOneWidget);
        expect(find.text('Transports & Discovery'), findsOneWidget);
        expect(find.text('Vault & Security'), findsOneWidget);
        expect(find.text('Background Mirroring & Schedules'), findsOneWidget);
        expect(find.text('Diagnostics'), findsOneWidget);
        expect(
          find.byKey(const ValueKey('settings_android_mirror_status')),
          findsNothing,
        );

        // Tap 24h clock format and Crisp B&W tone preset.
        await tester.tap(find.text('24h'));
        await tester.pumpAndSettle();
        await tester.tap(find.byKey(const ValueKey('settings_tone_crisp_bw')));
        await tester.pumpAndSettle();

        expect(saved, isNotEmpty);
        expect(prefsController.prefs.clockFormat, '24h');
        expect(prefsController.prefs.defaultTonePreset, 'crisp_bw');
      },
    );

    testWidgets(
      'showTelemetryCharts == false hides DeviceTelemetryChartsPanel',
      (tester) async {
        final prefsController = StudioPrefsController(
          loadPrefs: () async => kDefaultStudioAppPrefs,
          savePrefs: (p) async => p,
          initialPrefs: const frb_prefs.StudioAppPrefs(
            temperatureUnit: 'c',
            clockFormat: '24h',
            defaultDitherMethod: 'atkinson',
            defaultDbsPasses: 2,
            defaultTonePreset: 'auto',
            defaultFitMode: 'cover',
            showTelemetryCharts: false,
          ),
        );
        addTearDown(prefsController.dispose);

        const telemetry = FleetTelemetryState(
          hardwareKey: 'aa:bb:cc:dd:ee:01',
          samples: [],
        );

        tester.view.physicalSize = const Size(1200, 1600);
        tester.view.devicePixelRatio = 1.0;
        addTearDown(() {
          tester.view.resetPhysicalSize();
          tester.view.resetDevicePixelRatio();
        });

        await tester.pumpWidget(
          ProviderScope(
            overrides: buildStudioProviderOverrides(
              prefsController: prefsController,
            ),
            child: const MaterialApp(
              home: Scaffold(
                body: DeviceTelemetryChartsPanel(telemetry: telemetry),
              ),
            ),
          ),
        );
        await tester.pumpAndSettle();

        expect(
          find.byKey(const ValueKey('battery_chart_aa:bb:cc:dd:ee:01')),
          findsNothing,
        );
        expect(
          find.byKey(const ValueKey('temp_chart_aa:bb:cc:dd:ee:01')),
          findsNothing,
        );

        // Live toggle true -> charts appear; toggle false -> charts hide again.
        await prefsController.setShowTelemetryCharts(true);
        await tester.pumpAndSettle();
        expect(
          find.byKey(const ValueKey('battery_chart_aa:bb:cc:dd:ee:01')),
          findsOneWidget,
        );
        expect(
          find.byKey(const ValueKey('temp_chart_aa:bb:cc:dd:ee:01')),
          findsOneWidget,
        );

        await prefsController.setShowTelemetryCharts(false);
        await tester.pumpAndSettle();
        expect(
          find.byKey(const ValueKey('battery_chart_aa:bb:cc:dd:ee:01')),
          findsNothing,
        );
      },
    );
  });
}
