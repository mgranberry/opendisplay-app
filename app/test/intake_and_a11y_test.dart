// ignore_for_file: deprecated_member_use
import 'dart:async';

import 'package:file_selector/file_selector.dart' as fs;
import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:opendisplay_studio/main.dart';
import 'package:opendisplay_studio/src/android/widget_layout_composer.dart';
import 'package:opendisplay_studio/src/ble/universal_ble_adapter.dart';
import 'package:opendisplay_studio/src/bridge/studio_bridge.dart';
import 'package:opendisplay_studio/src/editor/photo_editor_controller.dart';
import 'package:opendisplay_studio/src/fleet/telemetry_charts.dart';
import 'package:opendisplay_studio/src/intake/image_intake.dart';
import 'package:opendisplay_studio/src/intake/web_image_intake_driver.dart';
import 'package:opendisplay_studio/src/platform/studio_platform_config.dart';
import 'package:opendisplay_studio/src/rust/api.dart' as frb;
import 'package:opendisplay_studio/src/widgets/transfer_progress_card.dart';
import 'package:opendisplay_studio/src/widgets/widget_layout_editor_controller.dart';
import 'package:opendisplay_studio/src/widgets/widget_layout_item_tile.dart';

class _FakeWebBridge implements WebImagePickerBridge {
  final StreamController<List<WebPickedImageFile>> _drops =
      StreamController<List<WebPickedImageFile>>.broadcast();

  void emitDrop(List<WebPickedImageFile> files) => _drops.add(files);

  @override
  Stream<List<WebPickedImageFile>> get droppedOrPastedImages => _drops.stream;

  @override
  Future<List<WebPickedImageFile>> pickImageFiles({
    required bool allowMultiple,
    required int maxItems,
  }) async => const [];

  @override
  void dispose() {
    unawaited(_drops.close());
  }
}

class _OfflineStudioBridge implements StudioBridge {
  @override
  Future<void> ensureInitialized() async {}

  @override
  List<frb.BridgeDeviceInfo> listScriptedDevices() => const [];

  @override
  BigInt allocateJobId() => BigInt.one;

  @override
  bool cancelUpload(BigInt jobId) => true;

  @override
  Future<frb.PreviewResponse> renderPreviewRgba(frb.PreviewRequest req) async =>
      frb.PreviewResponse(
        generation: req.generation,
        width: req.width,
        height: req.height,
        colorSchemeWire: req.colorSchemeWire,
        paletteId: 'ideal_mono',
        previewRgba: Uint8List(req.width * req.height * 4),
        canonicalPixels: Uint8List(req.width * req.height),
        fingerprintHex: '0' * 64,
      );

  @override
  Stream<frb.UploadProgressEvent> runScriptedUpload(
    frb.ScriptedUploadRequest req,
  ) => const Stream.empty();

  @override
  Future<frb.UploadSummary> runScriptedUploadOnce(
    frb.ScriptedUploadRequest req,
  ) async => frb.UploadSummary(
    jobId: req.jobId,
    deviceId: req.deviceId,
    outcome: 'completed',
    writes: BigInt.zero,
    retransmissions: BigInt.zero,
    rawBytes: BigInt.zero,
    encodedBytes: BigInt.zero,
    transferUs: BigInt.zero,
    refreshUs: BigInt.zero,
    e2EUs: BigInt.zero,
  );
}

class _NoopBleDriver implements BlePlatformDriver {
  @override
  Stream<BleAdapterStatus> get availabilityStream => const Stream.empty();

  @override
  Stream<BlePlatformAdv> get scanStream => const Stream.empty();

  @override
  Stream<bool> connectionStream(String deviceKey) => const Stream.empty();

  @override
  Stream<Uint8List> notificationStream(String deviceKey, String charUuid) =>
      const Stream.empty();

  @override
  Future<BleAdapterStatus> ensureReady({
    bool requestPermissions = true,
  }) async => BleAdapterStatus.ready;

  @override
  Future<void> startScan() async {}

  @override
  Future<void> stopScan() async {}

  @override
  Future<void> connect(String deviceKey) async {}

  @override
  Future<void> disconnect(String deviceKey) async {}

  @override
  Future<BleDiscoveredCharInfo> discoverOpenDisplayChar(
    String deviceKey,
  ) async => const BleDiscoveredCharInfo(
    serviceUuid: '00002446-0000-1000-8000-00805f9b34fb',
    characteristicUuid: '00002446-0000-1000-8000-00805f9b34fb',
    write: true,
    writeWithoutResponse: true,
    notify: true,
  );

  @override
  Future<int?> requestMtu(String deviceKey, int mtu) async => 247;

  @override
  Future<void> requestConnectionPriority(
    String deviceKey,
    BleConnectionPriorityHint priority,
  ) async {}

  @override
  Future<void> subscribeNotifications(
    String deviceKey,
    String serviceUuid,
    String charUuid,
  ) async {}

  @override
  Future<void> unsubscribe(
    String deviceKey,
    String serviceUuid,
    String charUuid,
  ) async {}

  @override
  Future<void> write(
    String deviceKey,
    String serviceUuid,
    String charUuid,
    Uint8List data, {
    required bool withResponse,
  }) async {}
}

void main() {
  group('FE-2 FileSelectorImageIntakeDriver & StudioPlatformConfig', () {
    test('Desktop and iOS wire FileSelectorImageIntakeDriver instead of NoopImageIntakeDriver', () {
      for (final platform in const [
        StudioRuntimePlatform.linux,
        StudioRuntimePlatform.macos,
        StudioRuntimePlatform.windows,
        StudioRuntimePlatform.ios,
      ]) {
        final cfg = StudioPlatformConfig.forPlatform(platform);
        final driver = cfg.createImageIntakeDriver?.call();
        expect(
          driver,
          isA<FileSelectorImageIntakeDriver>(),
          reason: 'Expected file_selector driver on ${platform.displayName}',
        );
      }

      const portable = StudioPlatformConfig.portable();
      expect(
        portable.createImageIntakeDriver?.call(),
        isA<FileSelectorImageIntakeDriver>(),
      );
    });

    test('reads XFile bytes, preserves order, enforces budgets, and reports rejections', () async {
      final driver = FileSelectorImageIntakeDriver(
        clock: () => DateTime.utc(2026, 12, 29, 6, 0, 0),
        maxFileBytes: 8,
        maxBatchBytes: 12,
        openFilesFn: ({acceptedTypeGroups = const []}) async => [
          fs.XFile.fromData(
            Uint8List.fromList([1, 2, 3, 4, 5, 6]),
            name: 'first.png',
            mimeType: 'image/png',
          ),
          fs.XFile.fromData(
            Uint8List.fromList([9, 9, 9]),
            name: 'notes.txt',
            mimeType: 'text/plain',
          ),
          fs.XFile.fromData(
            Uint8List(9),
            name: 'too_big.jpg',
            mimeType: 'image/jpeg',
          ),
          fs.XFile.fromData(
            Uint8List.fromList([7, 8, 9, 10]),
            name: 'second.webp',
            mimeType: 'image/webp',
          ),
          fs.XFile.fromData(
            Uint8List.fromList([1, 2, 3]),
            name: 'over_batch.png',
            mimeType: 'image/png',
          ),
        ],
      );

      final batch = await driver.pickVisualMedia(
        allowMultiple: true,
        maxItems: 10,
        retention: ImageRetentionMode.playlist,
      );
      expect(batch, isNotNull);
      expect(batch!.items, hasLength(5));
      expect(batch.items[0].isOk, isTrue);
      expect(batch.items[0].orderIndex, 0);
      expect(
        await driver.readItemBytes(batch.items[0]),
        equals([1, 2, 3, 4, 5, 6]),
      );
      expect(batch.items[1].errorCode, 'unsupported_mime');
      expect(batch.items[2].errorCode, 'file_too_large');
      expect(batch.items[3].isOk, isTrue);
      expect(batch.items[3].orderIndex, 3);
      expect(batch.items[4].errorCode, 'batch_too_large');

      final report = batch.report;
      expect(report, isNotNull);
      expect(report!.acceptedCount, 2);
      expect(report.rejectedFiles, hasLength(3));
      expect(report.hasRejections, isTrue);
      expect(report.summaryMessage, contains('Loaded 2 images'));
      expect(report.summaryMessage, contains('skipped 3 files'));
    });
  });

  group('FE-2 Synchronous Drop/Paste Snapshot & Rejection Reporting', () {
    test('evaluateSyncIntakeSnapshot enforces MIME, per-file, and batch budgets in order', () {
      final metas = [
        const SnapshottedFileMeta<String>(
          handle: 'h0',
          name: 'good1.png',
          mimeType: 'image/png',
          byteSize: 6,
          orderIndex: 0,
        ),
        const SnapshottedFileMeta<String>(
          handle: 'h1',
          name: 'doc.pdf',
          mimeType: 'application/pdf',
          byteSize: 4,
          orderIndex: 1,
        ),
        const SnapshottedFileMeta<String>(
          handle: 'h2',
          name: 'huge.jpg',
          mimeType: 'image/jpeg',
          byteSize: 12,
          orderIndex: 2,
        ),
        const SnapshottedFileMeta<String>(
          handle: 'h3',
          name: 'good2.webp',
          mimeType: 'image/webp',
          byteSize: 4,
          orderIndex: 3,
        ),
        const SnapshottedFileMeta<String>(
          handle: 'h4',
          name: 'overflow.png',
          mimeType: 'image/png',
          byteSize: 3,
          orderIndex: 4,
        ),
      ];

      final result = evaluateSyncIntakeSnapshot<String>(
        metas,
        imagesOnly: true,
        maxItems: 10,
        maxFileBytes: 10,
        maxBatchBytes: 12,
      );

      expect(result.accepted.map((m) => m.handle), equals(['h0', 'h3']));
      expect(
        result.rejected.map((r) => r.reasonCode),
        equals(['unsupported_mime', 'file_too_large', 'batch_too_large']),
      );
    });

    test('ImageIntakeController surfaces rejected files via onBatchReport and selects first valid item', () async {
      final bridge = _FakeWebBridge();
      final driver = WebImageIntakeDriver(bridge: bridge);
      IntakeBatchReport? seenReport;
      final controller = ImageIntakeController(
        driver: driver,
        onBatchReport: (r) => seenReport = r,
      );
      addTearDown(() {
        controller.dispose();
        driver.dispose();
      });

      await controller.initialize();
      bridge.emitDrop([
        WebPickedImageFile(
          name: 'bad.pdf',
          mimeType: 'application/pdf',
          bytes: Uint8List(0),
          errorCode: 'unsupported_mime',
          errorMessage: 'Unsupported file type',
          reportedByteSize: 123,
        ),
        WebPickedImageFile(
          name: 'ok.png',
          mimeType: 'image/png',
          bytes: Uint8List.fromList([137, 80, 78, 71]),
        ),
      ]);
      await Future<void>.delayed(Duration.zero);

      expect(seenReport, isNotNull);
      expect(seenReport!.acceptedCount, 1);
      expect(seenReport!.rejectedFiles, hasLength(1));
      expect(controller.selectedIndex, 1);
      expect(controller.selectedItem?.isOk, isTrue);
    });
  });

  group('FE-2 Responsive Draft Survival across 768 px resize & tab switch', () {
    testWidgets(
      'PhotoEditorController draft survives 768 px resize and Displays tab switch',
      (tester) async {
        final ble = BleBridgeController(driver: _NoopBleDriver());
        final intake = ImageIntakeController(
          driver: const NoopImageIntakeDriver(),
        );
        final draft = PhotoEditorController(
          ble: ble,
          intake: intake,
          listTonePresets: () async => const [],
          renderEncoded: (req) async => frb.PreviewResponse(
            generation: req.generation,
            width: 4,
            height: 4,
            colorSchemeWire: req.colorSchemeWire,
            paletteId: 'ideal_mono',
            previewRgba: Uint8List(4 * 4 * 4),
            canonicalPixels: Uint8List(4 * 4),
            fingerprintHex: '0' * 64,
          ),
          renderRgba: (req) async => frb.PreviewResponse(
            generation: req.generation,
            width: 4,
            height: 4,
            colorSchemeWire: req.colorSchemeWire,
            paletteId: 'ideal_mono',
            previewRgba: Uint8List(4 * 4 * 4),
            canonicalPixels: Uint8List(4 * 4),
            fingerprintHex: '0' * 64,
          ),
          enableAlgorithmThumbnails: false,
          debounce: Duration.zero,
        );
        addTearDown(() {
          draft.dispose();
          intake.dispose();
          ble.dispose();
        });

        await draft.setEncodedPhoto(Uint8List.fromList([1, 2, 3, 4]));
        await draft.setTone(exposure: 1.25);

        await tester.binding.setSurfaceSize(const Size(1100, 820));
        addTearDown(() => tester.binding.setSurfaceSize(null));

        await tester.pumpWidget(
          OpenDisplayStudioApp(
            platformConfig: const StudioPlatformConfig.portable(),
            bridge: _OfflineStudioBridge(),
            bleController: ble,
            intakeController: intake,
            editorDraftController: draft,
            autoDiscoverOnBoot: false,
          ),
        );
        await tester.pumpAndSettle();

        // Cross below the 768 px breakpoint (desktop -> mobile) and switch to Displays.
        await tester.binding.setSurfaceSize(const Size(600, 820));
        await tester.pumpAndSettle();
        await tester.tap(find.text('Displays'));
        await tester.pumpAndSettle();

        // Cross back above 768 px (mobile -> desktop) and verify draft is intact.
        await tester.binding.setSurfaceSize(const Size(1100, 820));
        await tester.pumpAndSettle();

        expect(draft.hasPhoto, isTrue);
        expect(draft.exposure, closeTo(1.25, 0.001));
      },
    );
  });

  group(
    'FE-2 WidgetLayoutItemTile keyboard, focus, semantics & 44x44 handles',
    () {
      testWidgets(
        'supports Arrow nudge, Shift+Arrow resize, Escape cancel, Delete, and >=44x44 handles',
        (tester) async {
          final focusNode = FocusNode();
          addTearDown(focusNode.dispose);

          final nudges = <(int, int)>[];
          final resizes = <(int, int)>[];
          var cancelled = 0;
          var deleted = 0;

          const item = WidgetLayoutItem(
            id: 'clock-1',
            kind: LayoutItemKind.widget,
            sourceId: 'clock-src',
            label: 'Desk Clock',
            x: 0.25,
            y: 0.25,
            w: 0.5,
            h: 0.5,
          );
          const metrics = DisplayMetricsSpec(panelWidth: 800, panelHeight: 480);

          await tester.pumpWidget(
            MaterialApp(
              home: Scaffold(
                body: SizedBox(
                  width: 400,
                  height: 240,
                  child: WidgetLayoutItemTile(
                    item: item,
                    isSelected: true,
                    isActive: true,
                    preview: null,
                    metrics: metrics,
                    canvasWidth: 400,
                    canvasHeight: 240,
                    focusNode: focusNode,
                    onTap: () {},
                    onDragStart: () {},
                    onDragUpdate: (_, _) {},
                    onDragEnd: () {},
                    onDragCancel: () => cancelled++,
                    onResizeStart: () {},
                    onResizeUpdate: (_, _, _) {},
                    onResizeEnd: () {},
                    onResizeCancel: () => cancelled++,
                    onKeyboardNudge: (dx, dy) => nudges.add((dx, dy)),
                    onKeyboardResize: (dw, dh) => resizes.add((dw, dh)),
                    onDelete: () => deleted++,
                  ),
                ),
              ),
            ),
          );

          // Verify all 4 edge handles and corner handle meet >= 44x44 hit targets.
          for (final edge in const [
            WidgetLayoutResizeEdge.left,
            WidgetLayoutResizeEdge.right,
            WidgetLayoutResizeEdge.top,
            WidgetLayoutResizeEdge.bottom,
          ]) {
            final size = tester.getSize(
              find.byKey(ValueKey('resize-edge-clock-1-${edge.name}')),
            );
            expect(size.width, greaterThanOrEqualTo(44));
            expect(size.height, greaterThanOrEqualTo(44));
          }
          final cornerSize = tester.getSize(
            find.byKey(const ValueKey('resize-clock-1')),
          );
          expect(cornerSize.width, greaterThanOrEqualTo(44));
          expect(cornerSize.height, greaterThanOrEqualTo(44));

          // Focus tile and dispatch keyboard shortcuts.
          focusNode.requestFocus();
          await tester.pump();

          await tester.sendKeyEvent(LogicalKeyboardKey.arrowRight);
          await tester.pump();
          expect(nudges, equals([(1, 0)]));

          await tester.sendKeyDownEvent(LogicalKeyboardKey.shiftLeft);
          await tester.sendKeyEvent(LogicalKeyboardKey.arrowDown);
          await tester.sendKeyUpEvent(LogicalKeyboardKey.shiftLeft);
          await tester.pump();
          expect(resizes, equals([(0, 1)]));

          await tester.sendKeyEvent(LogicalKeyboardKey.escape);
          await tester.pump();
          expect(cancelled, greaterThan(0));

          await tester.sendKeyEvent(LogicalKeyboardKey.delete);
          await tester.pump();
          expect(deleted, 1);

          // Verify Semantics summary.
          final semantics = tester.getSemantics(
            find.byType(WidgetLayoutItemTile),
          );
          expect(semantics.label, contains('Desk Clock'));
          expect(semantics.label, contains('grid cells'));
        },
      );
    },
  );

  group('FE-2 Reduced Motion (MediaQuery.disableAnimationsOf)', () {
    testWidgets(
      'ScanningPulseIndicator and TransferProgressBar halt repeating tickers under disableAnimations',
      (tester) async {
        await tester.pumpWidget(
          const MediaQuery(
            data: MediaQueryData(disableAnimations: true),
            child: Directionality(
              textDirection: TextDirection.ltr,
              child: Column(
                children: [
                  ScanningPulseIndicator(active: true),
                  TransferProgressBar(
                    ackedFraction: 0.62,
                    sentFraction: 0.80,
                    active: true,
                    refreshing: true,
                  ),
                ],
              ),
            ),
          ),
        );

        // If any repeating AnimationController Ticker were still running,
        // pumpAndSettle would time out and throw!
        await tester.pumpAndSettle();

        final progressSemantics = tester.getSemantics(
          find.byType(TransferProgressBar),
        );
        expect(progressSemantics.value, '62%');
      },
    );
  });

  group('FE-2 TelemetryHistoryChart sparkline gap breaks & Semantics', () {
    test(
      'splitSparklineSegments breaks path when dt > 2.5 * expectedCadence',
      () {
        // 1-minute cadence, then a 10-minute outage gap, then 1-minute cadence.
        const timestamps = [
          60000,
          120000,
          180000,
          780000, // 600s gap > 2.5 * 60s (150s)
          840000,
          900000,
        ];
        final segments = splitSparklineSegments(
          timestamps,
          sampleCount: timestamps.length,
        );
        expect(
          segments,
          equals([
            [0, 1, 2],
            [3, 4, 5],
          ]),
        );

        // Evenly spaced samples stay in one single contiguous segment.
        const contiguous = [1000, 2000, 3000, 4000];
        expect(
          splitSparklineSegments(contiguous, sampleCount: contiguous.length),
          equals([
            [0, 1, 2, 3],
          ]),
        );
      },
    );

    testWidgets('wraps TelemetryHistoryChart in descriptive Semantics', (
      tester,
    ) async {
      await tester.pumpWidget(
        const MaterialApp(
          home: Scaffold(
            body: TelemetryHistoryChart(
              title: 'Battery History (%)',
              unit: '%',
              values: [90, 88, 84],
              timestampsMs: [60000, 120000, 720000],
              ageLabel: '2m ago',
              accentColor: Colors.green,
            ),
          ),
        ),
      );

      final semantics = tester.getSemantics(find.byType(TelemetryHistoryChart));
      expect(
        semantics.label,
        contains('Battery History (%): 84%, falling, updated 2m ago'),
      );
    });
  });
}
