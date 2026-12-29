// ignore_for_file: deprecated_member_use
import 'dart:typed_data';

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:opendisplay_studio/src/ble/universal_ble_adapter.dart';
import 'package:opendisplay_studio/src/rust/ble.dart' as frb_ble;
import 'package:opendisplay_studio/src/shell/split_loupe_route.dart';
import 'package:opendisplay_studio/src/widgets/dither_loupe_controller.dart';
import 'package:opendisplay_studio/src/widgets/transfer_status_panel.dart';

class _FakeSplitLoupeBle extends BleBridgeController {
  _FakeSplitLoupeBle()
    : super(driver: UniversalBlePlatformDriver(), simulated: true);

  final Map<String, bool> _uploading = {};
  final Map<String, frb_ble.TransferProgressEvent> _progress = {};
  final Map<String, frb_ble.TransferSessionReport> _reports = {};
  final List<String?> cancelledDeviceKeys = [];

  @override
  bool isUploadingDevice(String deviceKey) => _uploading[deviceKey] ?? false;

  @override
  frb_ble.TransferProgressEvent? progressForDevice(String deviceKey) =>
      _progress[deviceKey];

  @override
  frb_ble.TransferSessionReport? reportForDevice(String deviceKey) =>
      _reports[deviceKey];

  void emitProgress(
    String deviceKey,
    frb_ble.TransferProgressEvent event, {
    bool uploading = true,
  }) {
    _uploading[deviceKey] = uploading;
    _progress[deviceKey] = event;
    notifyListeners();
  }

  void emitReport(String deviceKey, frb_ble.TransferSessionReport report) {
    _uploading[deviceKey] = false;
    _progress.remove(deviceKey);
    _reports[deviceKey] = report;
    notifyListeners();
  }

  @override
  Future<void> cancelUpload({String? deviceKey}) async {
    cancelledDeviceKeys.add(deviceKey);
    if (deviceKey != null) {
      emitReport(deviceKey, _report(deviceKey, 'cancelled'));
    }
  }
}

frb_ble.TransferProgressEvent _evt(
  String stage,
  double fraction, {
  int jobId = 1,
  int bytesSent = 0,
  int bytesAcked = 0,
  int totalBytes = 48000,
}) {
  return frb_ble.TransferProgressEvent(
    jobId: BigInt.from(jobId),
    stage: stage,
    fraction: fraction,
    bytesSent: BigInt.from(bytesSent),
    bytesAcked: BigInt.from(bytesAcked),
    totalBytes: BigInt.from(totalBytes),
    writes: BigInt.zero,
    elapsedMs: BigInt.zero,
    panelWidth: 800,
    panelHeight: 480,
    colorSchemeWire: 4,
  );
}

frb_ble.TransferSessionReport _report(String deviceKey, String outcome) {
  return frb_ble.TransferSessionReport(
    jobId: BigInt.one,
    connectionId: BigInt.one,
    deviceKey: deviceKey,
    simulated: false,
    attMtu: 247,
    maxWriteValue: 244,
    maxWriteNrValue: 244,
    configReadOk: true,
    panelWidth: 800,
    panelHeight: 480,
    colorSchemeWire: 4,
    compressedUpload: true,
    outcome: outcome,
    writes: BigInt.from(40),
    retransmissions: BigInt.zero,
    rawBytes: BigInt.from(48000),
    encodedBytes: BigInt.from(24000),
    transferUs: BigInt.from(1200000),
    refreshUs: BigInt.from(2000000),
    e2EUs: BigInt.from(3200000),
    error: null,
  );
}

void main() {
  testWidgets(
    'SplitLoupeRoute renders TransferStatusPanel.compactInline, scopes cancel, and dismisses cancelled report',
    (tester) async {
      const deviceKey = 'AA:BB:CC:DD:EE:01';
      final ble = _FakeSplitLoupeBle();
      addTearDown(ble.dispose);

      // Pre-existing completed report before opening Split Loupe should be
      // pre-seeded as dismissed so it does not flash on mount.
      ble.emitReport(deviceKey, _report(deviceKey, 'completed'));

      await tester.pumpWidget(
        MaterialApp(
          home: SplitLoupeRoute(
            encodedBytes: Uint8List(0),
            panelWidth: 800,
            panelHeight: 480,
            colorSchemeWire: 4,
            initialParams: const DitherLoupeParams(),
            onParamsChanged: (_) {},
            canSend: true,
            onSend: () async => false,
            ble: ble,
            deviceKey: deviceKey,
            displayName: 'Desk Tag',
          ),
        ),
      );
      await tester.pump();

      expect(find.byType(TransferStatusPanel), findsNothing);

      // Emit live upload progress -> Send CTA morphs IN-PLACE into compact inline
      // progress bar with Cancel (no duplicate 'Sending…' spinner button!).
      ble.emitProgress(
        deviceKey,
        _evt(
          'uploading',
          0.60,
          jobId: 7,
          bytesSent: 30000,
          bytesAcked: 24000,
          totalBytes: 48000,
        ),
      );
      await tester.pumpAndSettle();

      expect(
        find.byKey(const ValueKey('transfer_status_compact_active')),
        findsOneWidget,
      );
      expect(find.text('Sending…'), findsNothing);
      expect(find.text('60%'), findsOneWidget);
      expect(find.text('Cancel'), findsOneWidget);

      // Tapping Cancel scopes cancelUpload to deviceKey and transitions in-place
      // to neutral cancelled report.
      await tester.ensureVisible(find.text('Cancel'));
      await tester.tap(find.text('Cancel'));
      await tester.pumpAndSettle();

      expect(ble.cancelledDeviceKeys, [deviceKey]);
      expect(
        find.byKey(const ValueKey('transfer_status_compact_report')),
        findsOneWidget,
      );
      expect(find.text('Upload cancelled'), findsOneWidget);
      expect(find.text('Dismiss'), findsOneWidget);

      // Dismissing hides the cancelled report cleanly and restores the Send CTA.
      await tester.ensureVisible(find.text('Dismiss'));
      await tester.tap(find.text('Dismiss'));
      await tester.pumpAndSettle();

      expect(find.byType(TransferStatusPanel), findsNothing);
      expect(find.text('Send to Desk Tag'), findsOneWidget);
    },
  );
}
