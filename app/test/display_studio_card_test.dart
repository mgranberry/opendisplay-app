// ignore_for_file: deprecated_member_use
import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:opendisplay_studio/src/rust/ble.dart' as frb_ble;
import 'package:opendisplay_studio/src/widgets/display_studio_card.dart';

frb_ble.DiscoveredDisplay _tag({
  String key = 'AA:BB:CC:DD:EE:FF',
  String? name = 'Desk Frame',
  int? rssi = -58,
}) {
  return frb_ble.DiscoveredDisplay(
    deviceKey: key,
    scanGeneration: BigInt.one,
    localName: name,
    rssi: rssi,
    hasMsd: true,
    batteryMv: 3100,
    temperatureC: 22,
  );
}

frb_ble.ProbedDisplayConfig _config({
  String key = 'AA:BB:CC:DD:EE:FF',
  String? friendlyName,
  String? modelName,
  String? manufacturerName,
  String? deviceLocation,
  int activeWidthMm = 0,
  int activeHeightMm = 0,
  int screenDiagonalTenthsInch = 0,
  int displayCount = 1,
}) {
  return frb_ble.ProbedDisplayConfig(
    deviceKey: key,
    configReadOk: true,
    panelWidth: 800,
    panelHeight: 480,
    colorSchemeWire: 4,
    hasCalibration: true,
    driveModes: const [],
    friendlyName: friendlyName,
    modelName: modelName,
    manufacturerName: manufacturerName,
    deviceLocation: deviceLocation,
    activeWidthMm: activeWidthMm,
    activeHeightMm: activeHeightMm,
    screenDiagonalTenthsInch: screenDiagonalTenthsInch,
    displayCount: displayCount,
  );
}

Widget _wrap(Widget child) {
  return MaterialApp(
    home: Scaffold(
      body: SingleChildScrollView(
        padding: const EdgeInsets.all(16),
        child: child,
      ),
    ),
  );
}

void main() {
  testWidgets(
    'DisplayStudioCard shows placeholder bars before config and Claim/Ignore when unclaimed',
    (tester) async {
      var claimed = false;
      var ignored = false;

      await tester.pumpWidget(
        _wrap(
          DisplayStudioCard(
            tag: _tag(),
            isSelected: false,
            isClaimed: false,
            isProbing: true,
            isUploadingThis: false,
            anyUploading: false,
            onSelect: () {},
            onClaim: () => claimed = true,
            onIgnore: () => ignored = true,
            onPickPhoto: () {},
            onRotate: () {},
            onToggleFitMode: () {},
            onToggleAutoContrast: (_) {},
            onAlgorithmChanged: (_) {},
            onDriveModeChanged: (_) {},
            onPrevPhoto: () {},
            onNextPhoto: () {},
            onSend: () {},
            onCancelUpload: () {},
            onDismissReport: () {},
          ),
        ),
      );
      await tester.pump(const Duration(milliseconds: 50));

      expect(find.text('Desk Frame'), findsOneWidget);
      expect(find.text('Reading display…'), findsAtLeastNWidgets(1));
      expect(find.text('Claim'), findsOneWidget);
      expect(find.text('Ignore'), findsOneWidget);

      await tester.tap(find.text('Claim'));
      await tester.tap(find.text('Ignore'));
      expect(claimed, isTrue);
      expect(ignored, isTrue);
    },
  );

  testWidgets(
    'DisplayStudioCard keeps Adjust dropdown collapsed by default, expands on tap, and morphs to progress on upload',
    (tester) async {
      var isUploading = false;
      late StateSetter outerSetState;

      await tester.pumpWidget(
        _wrap(
          StatefulBuilder(
            builder: (context, setState) {
              outerSetState = setState;
              return DisplayStudioCard(
                tag: _tag(),
                isSelected: true,
                isClaimed: true,
                isProbing: false,
                isUploadingThis: isUploading,
                anyUploading: isUploading,
                config: _config(),
                hasPrimedPhoto: true,
                algorithm: 'dizzy',
                fitMode: 'cover',
                activeColorSchemeWire: 4,
                progress: isUploading
                    ? frb_ble.TransferProgressEvent(
                        jobId: BigInt.one,
                        stage: 'uploading',
                        fraction: 0.64,
                        bytesSent: BigInt.from(6400),
                        bytesAcked: BigInt.from(5200),
                        totalBytes: BigInt.from(10000),
                        elapsedMs: BigInt.from(900),
                        writes: BigInt.from(32),
                        panelWidth: 800,
                        panelHeight: 480,
                        colorSchemeWire: 4,
                      )
                    : null,
                onSelect: () {},
                onClaim: () {},
                onIgnore: () {},
                onPickPhoto: () {},
                onRotate: () {},
                onToggleFitMode: () {},
                onToggleAutoContrast: (_) {},
                onAlgorithmChanged: (_) {},
                onDriveModeChanged: (_) {},
                onPrevPhoto: () {},
                onNextPhoto: () {},
                onSend: () {},
                onCancelUpload: () {},
                onDismissReport: () {},
              );
            },
          ),
        ),
      );
      await tester.pumpAndSettle();

      expect(find.text('800 × 480 · Spectra 6'), findsOneWidget);
      expect(find.text('Adjust'), findsOneWidget);
      expect(find.text('Send'), findsOneWidget);
      // Collapsed by default: Dither Style is off-stage / zero-size in AnimatedCrossFade.
      expect(find.text('Smooth').hitTestable(), findsNothing);

      // Tap Adjust -> expands more-caret dropdown.
      await tester.tap(find.text('Adjust'));
      await tester.pumpAndSettle();
      expect(find.text('Dither Style'), findsOneWidget);
      expect(find.text('Dizzy'), findsOneWidget);
      expect(find.text('Smooth').hitTestable(), findsOneWidget);
      expect(find.text('Fill').hitTestable(), findsOneWidget);

      // Start uploading -> collapses adjustments and morphs to live progress.
      outerSetState(() => isUploading = true);
      await tester.pumpAndSettle();
      expect(find.text('Transferring image…'), findsOneWidget);
      expect(find.text('64%'), findsOneWidget);
      expect(find.text('Cancel'), findsOneWidget);
      expect(find.text('Adjust'), findsNothing);
    },
  );

  testWidgets(
    'DisplayStudioCard falls back to Rust config metadata when BLE localName is missing and renders channel bars',
    (tester) async {
      await tester.pumpWidget(
        _wrap(
          DisplayStudioCard(
            tag: _tag(name: null),
            isSelected: false,
            isClaimed: true,
            isProbing: false,
            isUploadingThis: false,
            anyUploading: false,
            config: _config(
              manufacturerName: 'Waveshare',
              deviceLocation: 'Kitchen',
              screenDiagonalTenthsInch: 75,
              displayCount: 2,
            ),
            onSelect: () {},
            onClaim: () {},
            onIgnore: () {},
            onPickPhoto: () {},
            onRotate: () {},
            onToggleFitMode: () {},
            onToggleAutoContrast: (_) {},
            onAlgorithmChanged: (_) {},
            onDriveModeChanged: (_) {},
            onPrevPhoto: () {},
            onNextPhoto: () {},
            onSend: () {},
            onCancelUpload: () {},
            onDismissReport: () {},
          ),
        ),
      );
      await tester.pumpAndSettle();

      expect(find.text('Waveshare 7.5" E-Paper'), findsOneWidget);
      expect(find.text('7.5" · 800 × 480 · Spectra 6'), findsOneWidget);
      expect(find.text('Waveshare · Kitchen · 2 displays'), findsOneWidget);
      expect(find.text('Tap to prime'), findsOneWidget);
    },
  );

  testWidgets(
    'DisplayStudioCard formats sub-KB uploads in bytes instead of 0.0 / 0.0 KB',
    (tester) async {
      await tester.pumpWidget(
        _wrap(
          DisplayStudioCard(
            tag: _tag(),
            isSelected: true,
            isClaimed: true,
            isProbing: false,
            isUploadingThis: true,
            anyUploading: true,
            config: _config(),
            hasPrimedPhoto: true,
            progress: frb_ble.TransferProgressEvent(
              jobId: BigInt.from(2),
              stage: 'uploading',
              fraction: 0.55,
              bytesSent: BigInt.from(30),
              bytesAcked: BigInt.from(20),
              totalBytes: BigInt.from(40),
              elapsedMs: BigInt.from(120),
              writes: BigInt.from(1),
              panelWidth: 800,
              panelHeight: 480,
              colorSchemeWire: 4,
            ),
            onSelect: () {},
            onClaim: () {},
            onIgnore: () {},
            onPickPhoto: () {},
            onRotate: () {},
            onToggleFitMode: () {},
            onToggleAutoContrast: (_) {},
            onAlgorithmChanged: (_) {},
            onDriveModeChanged: (_) {},
            onPrevPhoto: () {},
            onNextPhoto: () {},
            onSend: () {},
            onCancelUpload: () {},
            onDismissReport: () {},
          ),
        ),
      );
      await tester.pumpAndSettle();

      expect(find.text('20 / 40 B acked · 10 B pending'), findsOneWidget);
      expect(find.textContaining('0.0 / 0.0 KB'), findsNothing);
    },
  );
}
