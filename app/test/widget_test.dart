// ignore_for_file: deprecated_member_use
import 'dart:async';
import 'dart:typed_data';

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:opendisplay_studio/main.dart';
import 'package:opendisplay_studio/src/bridge/studio_bridge.dart';
import 'package:opendisplay_studio/src/rust/api.dart' as frb;
import 'package:opendisplay_studio/src/rust/ble.dart' as frb_ble;
import 'package:opendisplay_studio/src/widgets/transfer_status_panel.dart';
import 'package:opendisplay_studio/src/widgets/transfer_status_view.dart';

class _FakeStudioBridge implements StudioBridge {
  int _nextJob = 1;
  final List<BigInt> cancelledJobs = [];
  final Map<BigInt, Completer<frb.PreviewResponse>> pendingPreviews = {};
  StreamController<frb.UploadProgressEvent>? activeStream;
  int uploadOnceCalls = 0;

  @override
  Future<void> ensureInitialized() async {}

  @override
  List<frb.BridgeDeviceInfo> listScriptedDevices() => const [
    frb.BridgeDeviceInfo(
      id: 'scripted-mono-odd',
      label: 'scripted-mono-odd (9×3)',
      width: 9,
      height: 3,
      colorSchemeWire: 0,
      supportsPipe: false,
      supportsCompression: true,
      supportsPartial: true,
      supportsFastRefresh: false,
    ),
    frb.BridgeDeviceInfo(
      id: 'scripted-pipe-24x8',
      label: 'scripted-pipe-24x8 (24×8)',
      width: 24,
      height: 8,
      colorSchemeWire: 0,
      supportsPipe: true,
      supportsCompression: true,
      supportsPartial: false,
      supportsFastRefresh: false,
    ),
  ];

  @override
  BigInt allocateJobId() => BigInt.from(_nextJob++);

  @override
  bool cancelUpload(BigInt jobId) {
    cancelledJobs.add(jobId);
    return true;
  }

  @override
  Future<frb.PreviewResponse> renderPreviewRgba(frb.PreviewRequest req) {
    final c = Completer<frb.PreviewResponse>();
    pendingPreviews[req.generation] = c;
    return c.future;
  }

  void completePreview(BigInt generation, {String paletteId = 'ideal_mono'}) {
    final c = pendingPreviews.remove(generation)!;
    const w = 9;
    const h = 3;
    c.complete(
      frb.PreviewResponse(
        generation: generation,
        width: w,
        height: h,
        colorSchemeWire: 0,
        paletteId: paletteId,
        previewRgba: Uint8List.fromList(List<int>.filled(w * h * 4, 255)),
        canonicalPixels: Uint8List.fromList(List<int>.filled(w * h, 1)),
        fingerprintHex: '${generation.toString().padLeft(4, '0')}${'a' * 60}',
      ),
    );
  }

  @override
  Stream<frb.UploadProgressEvent> runScriptedUpload(
    frb.ScriptedUploadRequest req,
  ) {
    activeStream = StreamController<frb.UploadProgressEvent>();
    return activeStream!.stream;
  }

  @override
  Future<frb.UploadSummary> runScriptedUploadOnce(
    frb.ScriptedUploadRequest req,
  ) async {
    uploadOnceCalls += 1;
    return frb.UploadSummary(
      jobId: req.jobId,
      deviceId: req.deviceId,
      outcome: 'completed',
      writes: BigInt.from(4),
      retransmissions: BigInt.zero,
      rawBytes: BigInt.from(27),
      encodedBytes: BigInt.from(16),
      transferUs: BigInt.from(2000),
      refreshUs: BigInt.zero,
      e2EUs: BigInt.from(2000),
      error: null,
    );
  }
}

void main() {
  test(
    'stale preview suppression, cancel, resend, and zero callbacks after dispose',
    () async {
      final bridge = _FakeStudioBridge();
      final controller = StudioUploadController(bridge: bridge);
      var notifications = 0;
      controller.addListener(() => notifications += 1);

      // Start initialization + generation 1 preview.
      final initFuture = controller.initialize();
      await Future<void>.delayed(Duration.zero);
      expect(bridge.pendingPreviews.containsKey(BigInt.one), isTrue);

      // Trigger generation 2 before generation 1 resolves.
      final gen2Future = controller.setAlgorithm('ordered');
      await Future<void>.delayed(Duration.zero);
      expect(bridge.pendingPreviews.containsKey(BigInt.two), isTrue);

      // Deliver generation 2 first, then stale generation 1.
      bridge.completePreview(BigInt.two, paletteId: 'gen2_palette');
      await gen2Future;
      bridge.completePreview(BigInt.one, paletteId: 'stale_gen1');
      await initFuture;

      expect(controller.previewGeneration, BigInt.two);
      expect(controller.latestPreview?.paletteId, 'gen2_palette');
      expect(controller.previewRgba, isNotNull);
      expect(controller.canonicalPixels, isNotNull);

      // Start streaming upload and cancel mid-flight.
      final sendFuture = controller.send();
      await Future<void>.delayed(Duration.zero);
      expect(controller.jobState, UploadJobState.running);
      final firstJob = controller.activeJobId!;
      await controller.cancel();
      await sendFuture;
      expect(bridge.cancelledJobs, contains(firstJob));
      expect(controller.jobState, UploadJobState.cancelled);

      // Resend via single-call upload allocates a fresh job ID.
      final summary = await controller.sendOnce();
      expect(summary?.outcome, 'completed');
      expect(controller.activeJobId, isNot(firstJob));
      expect(controller.jobState, UploadJobState.completed);

      // Queue another preview + stream, then dispose: verify buffer release and zero callbacks.
      unawaited(controller.setAlgorithm('dizzy'));
      unawaited(controller.send());
      await Future<void>.delayed(Duration.zero);
      final notificationsAtDispose = notifications;
      controller.dispose();

      expect(controller.previewRgba, isNull);
      expect(controller.canonicalPixels, isNull);
      expect(controller.latestPreview, isNull);

      bridge.completePreview(BigInt.from(3), paletteId: 'post_dispose');
      bridge.activeStream?.add(
        frb.UploadProgressEvent(
          jobId: controller.activeJobId ?? BigInt.zero,
          stage: 'writing',
          bytesSent: BigInt.one,
          totalBytes: BigInt.from(10),
          elapsedMs: BigInt.one,
        ),
      );
      await bridge.activeStream?.close();
      await Future<void>.delayed(Duration.zero);

      expect(notifications, notificationsAtDispose);
    },
  );

  testWidgets('StudioShellPage renders warm-paper shell and sends/resends', (
    WidgetTester tester,
  ) async {
    tester.view.physicalSize = const Size(1280, 800);
    tester.view.devicePixelRatio = 1.0;
    addTearDown(() {
      tester.view.resetPhysicalSize();
      tester.view.resetDevicePixelRatio();
    });

    final bridge = _FakeStudioBridge();
    await tester.pumpWidget(OpenDisplayStudioApp(bridge: bridge));
    await tester.pump();
    bridge.completePreview(BigInt.one);
    await tester.pumpAndSettle();

    expect(find.text('OpenDisplay Studio'), findsOneWidget);
    await tester.tap(find.text('Settings'));
    await tester.pumpAndSettle();

    final settingsScrollable = find
        .descendant(
          of: find.byKey(const ValueKey('settings_view')),
          matching: find.byType(Scrollable),
        )
        .first;
    await tester.scrollUntilVisible(
      find.byKey(const ValueKey('settings_virtual_device_expansion')),
      300,
      scrollable: settingsScrollable,
    );
    await tester.ensureVisible(
      find.byKey(const ValueKey('settings_virtual_device_expansion')),
    );
    await tester.pumpAndSettle();
    await tester.tap(
      find.byKey(const ValueKey('settings_virtual_device_expansion')),
    );
    await tester.pumpAndSettle();
    await tester.scrollUntilVisible(
      find.text('Resend'),
      300,
      scrollable: settingsScrollable,
    );

    expect(find.text('scripted-mono-odd (9×3)'), findsOneWidget);
    expect(find.text('Send'), findsOneWidget);
    expect(find.text('Resend'), findsOneWidget);

    await tester.ensureVisible(find.text('Send'));
    await tester.pumpAndSettle();
    await tester.tap(find.text('Send'));
    await tester.pumpAndSettle();
    expect(bridge.uploadOnceCalls, 1);
    expect(find.textContaining('outcome: completed'), findsOneWidget);

    await tester.tap(find.text('Resend'));
    await tester.pumpAndSettle();
    expect(bridge.uploadOnceCalls, 2);

    // Unmount widget cleanly without post-dispose errors.
    await tester.pumpWidget(const SizedBox.shrink());
    await tester.pump();
  });

  testWidgets('TransferStatusPanel animates stages and disposes cleanly', (
    WidgetTester tester,
  ) async {
    Future<void> pumpStage(
      String stage,
      double fraction, {
      bool uploading = true,
      frb_ble.TransferSessionReport? report,
    }) async {
      final snapshot = TransferStatusSnapshot.fromBle(
        isUploading: uploading,
        report: report,
        displayName: 'X4',
        progress: frb_ble.TransferProgressEvent(
          jobId: BigInt.one,
          stage: stage,
          fraction: fraction,
          bytesSent: BigInt.from(2400),
          bytesAcked: BigInt.from(2400),
          totalBytes: BigInt.from(4800),
          writes: BigInt.from(12),
          elapsedMs: BigInt.from(500),
          panelWidth: 800,
          panelHeight: 480,
          colorSchemeWire: 4,
        ),
      );
      await tester.pumpWidget(
        MaterialApp(
          home: Scaffold(
            body: TransferStatusPanel.cardStage(snapshot: snapshot),
          ),
        ),
      );
      await tester.pump(const Duration(milliseconds: 120));
    }

    await pumpStage('connecting', 0.05);
    expect(find.text('Connecting…'), findsOneWidget);

    await pumpStage('uploading', 0.55);
    expect(find.textContaining('2.3 / 4.7 KB acked'), findsOneWidget);
    expect(find.text('55%'), findsOneWidget);

    await pumpStage('refreshing', 0.92);
    expect(find.text('Refreshing e-paper…'), findsOneWidget);

    await pumpStage(
      'completed',
      1.0,
      uploading: false,
      report: frb_ble.TransferSessionReport(
        jobId: BigInt.one,
        connectionId: BigInt.one,
        deviceKey: 'X4',
        simulated: false,
        attMtu: 247,
        maxWriteValue: 244,
        maxWriteNrValue: 244,
        configReadOk: true,
        panelWidth: 800,
        panelHeight: 480,
        colorSchemeWire: 0,
        compressedUpload: true,
        outcome: 'completed',
        writes: BigInt.from(20),
        retransmissions: BigInt.zero,
        rawBytes: BigInt.from(48000),
        encodedBytes: BigInt.from(4800),
        transferUs: BigInt.from(1200000),
        refreshUs: BigInt.from(800000),
        e2EUs: BigInt.from(2000000),
        error: null,
      ),
    );
    await tester.pumpAndSettle();
    expect(find.text('Sent to X4'), findsOneWidget);

    // Dispose cleanly with zero active ticker leaks.
    await tester.pumpWidget(const SizedBox.shrink());
    await tester.pump();
  });
}
