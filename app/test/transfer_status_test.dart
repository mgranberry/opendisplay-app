// ignore_for_file: deprecated_member_use
import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:opendisplay_studio/src/rust/ble.dart' as frb_ble;
import 'package:opendisplay_studio/src/widgets/transfer_status_panel.dart';
import 'package:opendisplay_studio/src/widgets/transfer_status_view.dart';

frb_ble.TransferProgressEvent _evt(
  String stage,
  double fraction, {
  int bytesSent = 0,
  int bytesAcked = 0,
  int totalBytes = 0,
}) {
  return frb_ble.TransferProgressEvent(
    jobId: BigInt.one,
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

frb_ble.TransferSessionReport _report(String outcome, {String? error}) {
  return frb_ble.TransferSessionReport(
    jobId: BigInt.one,
    connectionId: BigInt.one,
    deviceKey: 'AA:BB:CC:DD:EE:01',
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
    error: error,
  );
}

void main() {
  test('TransferStatusSnapshot maps monotonic stages and hides bytes in refreshing', () {
    final connecting = TransferStatusSnapshot.fromBle(
      progress: _evt('connecting', 0.05),
      isUploading: true,
      report: null,
    );
    expect(connecting.phase, isA<TransferActive>());
    expect((connecting.phase as TransferActive).detail, 'Connecting…');
    expect(connecting.percent, 5);

    final negotiating = TransferStatusSnapshot.fromBle(
      progress: _evt('negotiating', 0.12),
      isUploading: true,
      report: null,
    );
    expect((negotiating.phase as TransferActive).detail, 'Negotiating…');
    expect(negotiating.percent, 12);

    final readingCfg = TransferStatusSnapshot.fromBle(
      progress: _evt('reading_config', 0.18),
      isUploading: true,
      report: null,
    );
    expect((readingCfg.phase as TransferActive).detail, 'Reading display config…');
    expect(readingCfg.percent, 18);

    final uploading = TransferStatusSnapshot.fromBle(
      progress: _evt(
        'uploading',
        0.55,
        bytesSent: 24576,
        bytesAcked: 16384,
        totalBytes: 49152,
      ),
      isUploading: true,
      report: null,
    );
    final upActive = uploading.phase as TransferActive;
    expect(upActive.detail, '16.0 / 48.0 KB acked · 8.0 KB pending');
    expect(upActive.sentFraction, greaterThanOrEqualTo(upActive.ackedFraction));

    final refreshing = TransferStatusSnapshot.fromBle(
      progress: _evt(
        'refreshing',
        0.92,
        bytesSent: 49152,
        bytesAcked: 49152,
        totalBytes: 49152,
      ),
      isUploading: true,
      report: null,
    );
    final refActive = refreshing.phase as TransferActive;
    expect(refActive.detail, 'Refreshing e-paper…');
    expect(refActive.detail, isNot(contains('KB acked')));
    expect(refActive.refreshing, isTrue);
  });

  test('TransferStatusSnapshot gives neutral cancelled and friendly StartRejected', () {
    final cancelled = TransferStatusSnapshot.fromBle(
      progress: null,
      isUploading: false,
      report: _report('cancelled', error: 'Transport("disconnected")'),
    );
    expect(cancelled.phase, isA<TransferCancelled>());
    expect(cancelled.tone, TransferTone.neutral);
    expect((cancelled.phase as TransferCancelled).message, 'Upload cancelled');

    final uncertain = TransferStatusSnapshot.fromBle(
      progress: null,
      isUploading: false,
      report: _report('uncertain'),
    );
    expect(uncertain.phase, isA<TransferUncertain>());
    expect(uncertain.tone, TransferTone.warning);

    final busy = TransferStatusSnapshot.fromBle(
      progress: null,
      isUploading: false,
      report: _report('error', error: 'StartRejected(Busy)'),
    );
    expect(busy.phase, isA<TransferFailed>());
    expect(
      (busy.phase as TransferFailed).message,
      'Display is busy with another transfer — try again in a moment',
    );
  });

  testWidgets('TransferStatusPanel.compactInline renders active bar and cancel', (
    tester,
  ) async {
    var cancelled = false;
    final snap = TransferStatusSnapshot.fromBle(
      progress: _evt('refreshing', 0.92),
      isUploading: true,
      report: null,
    );
    await tester.pumpWidget(
      MaterialApp(
        home: Scaffold(
          body: TransferStatusPanel.compactInline(
            snapshot: snap,
            onCancel: () => cancelled = true,
          ),
        ),
      ),
    );
    expect(find.byKey(const ValueKey('transfer_status_compact_active')), findsOneWidget);
    expect(find.text('Refreshing e-paper…'), findsOneWidget);
    expect(find.text('92%'), findsOneWidget);
    await tester.tap(find.text('Cancel'));
    expect(cancelled, isTrue);
  });
}
