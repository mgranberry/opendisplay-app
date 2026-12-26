// ignore_for_file: deprecated_member_use
import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:opendisplay_studio/src/ble/universal_ble_adapter.dart';
import 'package:opendisplay_studio/src/editor/photo_editor_controller.dart';
import 'package:opendisplay_studio/src/editor/photo_editor_screen.dart';
import 'package:opendisplay_studio/src/intake/image_intake.dart';
import 'package:opendisplay_studio/src/rust/ble.dart' as frb_ble;
import 'package:opendisplay_studio/src/widgets/transfer_status_panel.dart';
import 'package:opendisplay_studio/src/widgets/transfer_status_view.dart';

frb_ble.TransferProgressEvent _evt(
  String stage,
  double fraction, {
  int jobId = 1,
  int bytesSent = 0,
  int bytesAcked = 0,
  int totalBytes = 0,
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
  test(
    'TransferStatusSnapshot maps all monotonic stages and hides bytes outside uploading',
    () {
      final idle = TransferStatusSnapshot.fromBle(
        progress: null,
        isUploading: false,
        report: null,
      );
      expect(idle.phase, isA<TransferIdle>());
      expect(idle.isIdle, isTrue);
      expect(idle.percent, 0);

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
      expect(
        (readingCfg.phase as TransferActive).detail,
        'Reading display config…',
      );
      expect(readingCfg.percent, 18);

      final probing = TransferStatusSnapshot.fromBle(
        progress: _evt('probing', 0.18),
        isUploading: true,
        report: null,
      );
      expect(
        (probing.phase as TransferActive).detail,
        'Reading display config…',
      );
      expect(probing.percent, 18);

      final dithering = TransferStatusSnapshot.fromBle(
        progress: _evt('dithering', 0.22, totalBytes: 49152),
        isUploading: true,
        report: null,
      );
      expect((dithering.phase as TransferActive).detail, 'Preparing image…');
      expect(dithering.percent, 22);

      final uploadingSubKb = TransferStatusSnapshot.fromBle(
        progress: _evt(
          'uploading',
          0.55,
          bytesSent: 400,
          bytesAcked: 300,
          totalBytes: 512,
        ),
        isUploading: true,
        report: null,
      );
      expect(
        (uploadingSubKb.phase as TransferActive).detail,
        '300 / 512 B acked · 100 B pending',
      );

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
      expect(upActive.refreshing, isFalse);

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
      expect(refreshing.percent, 92);
    },
  );

  test(
    'TransferStatusSnapshot enforces monotonic clamping and safe bounds for NaN / >0.92 acked',
    () {
      // Stage floor prevents lower fraction from regressing a stage.
      final lowRefresh = TransferStatusSnapshot.fromBle(
        progress: _evt('refreshing', 0.40),
        isUploading: true,
        report: null,
      );
      expect((lowRefresh.phase as TransferActive).ackedFraction, closeTo(0.92, 1e-6));
      expect(lowRefresh.percent, 92);

      // Previous snapshot prevents backwards progress jumps for the SAME jobId.
      final dithering = TransferStatusSnapshot.fromBle(
        progress: _evt('dithering', 0.22, jobId: 7),
        isUploading: true,
        report: null,
      );
      final regressedConnect = TransferStatusSnapshot.fromBle(
        progress: _evt('connecting', 0.12, jobId: 7),
        isUploading: true,
        report: null,
        previous: dithering,
      );
      expect(
        (regressedConnect.phase as TransferActive).ackedFraction,
        closeTo(0.22, 1e-6),
      );

      // A NEW jobId (send -> cancel at 60% -> resend) must NOT inherit the old job's floor!
      final oldJob60 = TransferStatusSnapshot.fromBle(
        progress: _evt('uploading', 0.60, jobId: 7),
        isUploading: true,
        report: null,
      );
      final newJobConnect = TransferStatusSnapshot.fromBle(
        progress: _evt('connecting', 0.05, jobId: 8),
        isUploading: true,
        report: null,
        previous: oldJob60,
      );
      expect(
        (newJobConnect.phase as TransferActive).ackedFraction,
        closeTo(0.05, 1e-6),
      );
      expect(newJobConnect.percent, 5);

      // NaN fraction falls back safely to stage floor without throwing.
      final nanEvt = TransferStatusSnapshot.fromBle(
        progress: _evt('uploading', double.nan),
        isUploading: true,
        report: null,
      );
      expect((nanEvt.phase as TransferActive).ackedFraction, closeTo(0.25, 1e-6));
      expect(nanEvt.percent, 25);

      // Uploading with ackedFraction > 0.92 must not throw ArgumentError in clamp.
      final highUpload = TransferStatusSnapshot.fromBle(
        progress: _evt(
          'uploading',
          0.96,
          bytesSent: 49152,
          bytesAcked: 49152,
          totalBytes: 49152,
        ),
        isUploading: true,
        report: null,
      );
      final highActive = highUpload.phase as TransferActive;
      expect(highActive.ackedFraction, closeTo(0.96, 1e-6));
      expect(highActive.sentFraction, closeTo(0.96, 1e-6));
      expect(highUpload.percent, 96);
    },
  );

  test(
    'TransferStatusSnapshot maps completed, neutral cancelled, uncertain, StartRejected, and generic error',
    () {
      final completed = TransferStatusSnapshot.fromBle(
        progress: null,
        isUploading: false,
        report: _report('completed'),
        displayName: 'Kitchen Display',
      );
      expect(completed.phase, isA<TransferCompleted>());
      expect(completed.tone, TransferTone.success);
      expect(completed.percent, 100);
      expect(
        (completed.phase as TransferCompleted).message,
        'Sent to Kitchen Display',
      );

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
      expect(
        (uncertain.phase as TransferUncertain).message,
        'Display state uncertain — verify screen before resending',
      );

      final busy = TransferStatusSnapshot.fromBle(
        progress: null,
        isUploading: false,
        report: _report('error', error: 'StartRejected(Busy)'),
      );
      expect(busy.phase, isA<TransferFailed>());
      expect(busy.tone, TransferTone.error);
      expect(
        (busy.phase as TransferFailed).message,
        'Display is busy with another transfer — try again in a moment',
      );

      for (final outcome in const ['busy', 'target_recovering']) {
        final snap = TransferStatusSnapshot.fromBle(
          progress: null,
          isUploading: false,
          report: _report(outcome),
        );
        expect(snap.phase, isA<TransferFailed>());
        expect(
          (snap.phase as TransferFailed).message,
          'Display is busy with another transfer — try again in a moment',
        );
      }

      final genericFail = TransferStatusSnapshot.fromBle(
        progress: null,
        isUploading: false,
        report: _report('error', error: ''),
      );
      expect(
        (genericFail.phase as TransferFailed).message,
        'Transfer did not complete',
      );
    },
  );

  testWidgets(
    'TransferStatusPanel.cardStage preserves upload_stage/report_stage keys and actions',
    (tester) async {
      var cancelled = false;
      var dismissed = false;

      // Active stage -> ValueKey('upload_stage')
      await tester.pumpWidget(
        MaterialApp(
          home: Scaffold(
            body: TransferStatusPanel.cardStage(
              snapshot: TransferStatusSnapshot.fromBle(
                progress: _evt(
                  'uploading',
                  0.60,
                  bytesSent: 30720,
                  bytesAcked: 24576,
                  totalBytes: 49152,
                ),
                isUploading: true,
                report: null,
              ),
              onCancel: () => cancelled = true,
            ),
          ),
        ),
      );
      expect(find.byKey(const ValueKey('upload_stage')), findsOneWidget);
      expect(find.text('24.0 / 48.0 KB acked · 6.0 KB pending'), findsOneWidget);
      expect(find.text('60%'), findsOneWidget);
      await tester.tap(find.text('Cancel'));
      expect(cancelled, isTrue);

      // Cancelled report -> ValueKey('report_stage') with neutral Dismiss action.
      await tester.pumpWidget(
        MaterialApp(
          home: Scaffold(
            body: TransferStatusPanel.cardStage(
              snapshot: TransferStatusSnapshot.fromBle(
                progress: null,
                isUploading: false,
                report: _report('cancelled'),
              ),
              onDismiss: () => dismissed = true,
            ),
          ),
        ),
      );
      expect(find.byKey(const ValueKey('report_stage')), findsOneWidget);
      expect(find.text('Upload cancelled'), findsOneWidget);
      expect(find.text('Dismiss'), findsOneWidget);
      await tester.tap(find.text('Dismiss'));
      expect(dismissed, isTrue);
    },
  );

  testWidgets(
    'TransferStatusPanel.compactInline renders active bar, reports, idle shrink, and actions',
    (tester) async {
      var cancelled = false;
      var acknowledged = false;

      // Idle -> SizedBox.shrink
      await tester.pumpWidget(
        const MaterialApp(
          home: Scaffold(
            body: TransferStatusPanel.compactInline(
              snapshot: TransferStatusSnapshot.idle,
            ),
          ),
        ),
      );
      expect(
        find.byKey(const ValueKey('transfer_status_compact_active')),
        findsNothing,
      );
      expect(
        find.byKey(const ValueKey('transfer_status_compact_report')),
        findsNothing,
      );

      // Active refreshing -> hides byte counts, shows Cancel
      await tester.pumpWidget(
        MaterialApp(
          home: Scaffold(
            body: TransferStatusPanel.compactInline(
              snapshot: TransferStatusSnapshot.fromBle(
                progress: _evt(
                  'refreshing',
                  0.92,
                  bytesSent: 49152,
                  bytesAcked: 49152,
                  totalBytes: 49152,
                ),
                isUploading: true,
                report: null,
              ),
              onCancel: () => cancelled = true,
            ),
          ),
        ),
      );
      expect(
        find.byKey(const ValueKey('transfer_status_compact_active')),
        findsOneWidget,
      );
      expect(find.text('Refreshing e-paper…'), findsOneWidget);
      expect(find.text('92%'), findsOneWidget);
      await tester.tap(find.text('Cancel'));
      expect(cancelled, isTrue);

      // Uncertain report -> Acknowledge button
      await tester.pumpWidget(
        MaterialApp(
          home: Scaffold(
            body: TransferStatusPanel.compactInline(
              snapshot: TransferStatusSnapshot.fromBle(
                progress: null,
                isUploading: false,
                report: _report('uncertain'),
              ),
              onDismiss: () => acknowledged = true,
            ),
          ),
        ),
      );
      expect(
        find.byKey(const ValueKey('transfer_status_compact_report')),
        findsOneWidget,
      );
      expect(find.text('Acknowledge'), findsOneWidget);
      await tester.tap(find.text('Acknowledge'));
      expect(acknowledged, isTrue);
    },
  );

  testWidgets(
    'PhotoEditorScreen renders no TransferStatusPanel for offline reference panels',
    (tester) async {
      final ble = BleBridgeController(
        driver: UniversalBlePlatformDriver(),
        simulated: true,
      );
      final intake = ImageIntakeController(
        driver: const NoopImageIntakeDriver(),
      );
      final controller = PhotoEditorController(
        ble: ble,
        intake: intake,
        debounce: Duration.zero,
      );
      addTearDown(controller.dispose);
      addTearDown(intake.dispose);
      addTearDown(ble.dispose);

      await tester.pumpWidget(
        MaterialApp(
          home: PhotoEditorScreen(
            ble: ble,
            intake: intake,
            controller: controller,
          ),
        ),
      );
      await tester.pump();

      expect(controller.selectedPanel.deviceKey, isNull);
      expect(find.byType(TransferStatusPanel), findsNothing);
    },
  );
}
