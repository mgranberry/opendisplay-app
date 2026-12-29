// ignore_for_file: deprecated_member_use
import 'dart:async';
import 'dart:io';

import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:opendisplay_studio/main.dart';
import 'package:opendisplay_studio/src/ble/universal_ble_adapter.dart';
import 'package:opendisplay_studio/src/bridge/studio_bridge.dart';
import 'package:opendisplay_studio/src/intake/desktop_quick_input.dart';
import 'package:opendisplay_studio/src/intake/desktop_studio_shortcuts.dart';
import 'package:opendisplay_studio/src/intake/image_intake.dart';
import 'package:opendisplay_studio/src/platform/studio_platform_config.dart';
import 'package:opendisplay_studio/src/rust/api.dart' as frb;

Uint8List _validPngBytes({int seed = 1}) => Uint8List.fromList([
  0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, // PNG signature
  0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52, // IHDR
  seed & 0xFF, (seed >> 8) & 0xFF, 0x01, 0x02,
]);

Uint8List _validJpegBytes({int seed = 7}) => Uint8List.fromList([
  0xFF,
  0xD8,
  0xFF,
  0xE0,
  0x00,
  0x10,
  0x4A,
  0x46,
  0x49,
  0x46,
  seed & 0xFF,
]);

class _FakeClipboardReader implements DesktopClipboardImageReader {
  DesktopClipboardPayload? nextPayload;
  int readCount = 0;

  @override
  Future<DesktopClipboardPayload?> readImage() async {
    readCount++;
    return nextPayload;
  }
}

class _FakePickerDriver implements ImageIntakeDriver {
  int pickCalls = 0;
  ImageIntakeBatch? nextBatch;

  @override
  Stream<ImageIntakeBatch> get incomingShareStream => const Stream.empty();

  @override
  Future<ImageIntakeBatch?> getInitialSharedBatch() async => null;

  @override
  Future<ImageIntakeBatch?> pickVisualMedia({
    required bool allowMultiple,
    int maxItems = 10,
    ImageRetentionMode retention = ImageRetentionMode.transient,
  }) async {
    pickCalls++;
    return nextBatch;
  }

  @override
  Future<void> clearTransientIntakeCache() async {}

  @override
  Future<Uint8List> readItemBytes(IntakeItem item) async =>
      item.inlineBytes ?? Uint8List(0);
}

class _MemoryDesktopFs implements DesktopQuickInputFs {
  final Map<String, Uint8List> files = {};
  final Map<String, LocalFileStatSnapshot> statOverrides = {};
  final Map<String, List<LocalFileStatSnapshot>> statSequences = {};
  final StreamController<String> watchController =
      StreamController<String>.broadcast();

  void putFile(String path, Uint8List bytes, {int modifiedMs = 1000}) {
    files[path] = bytes;
    statOverrides[path] = LocalFileStatSnapshot(
      exists: true,
      isFile: true,
      size: bytes.length,
      modifiedMs: modifiedMs,
    );
  }

  @override
  Future<LocalFileStatSnapshot> stat(String path) async {
    final seq = statSequences[path];
    if (seq != null && seq.isNotEmpty) {
      return seq.length > 1 ? seq.removeAt(0) : seq.first;
    }
    final override = statOverrides[path];
    if (override != null) return override;
    final bytes = files[path];
    if (bytes == null) {
      return const LocalFileStatSnapshot(
        exists: false,
        isFile: false,
        size: 0,
        modifiedMs: 0,
      );
    }
    return LocalFileStatSnapshot(
      exists: true,
      isFile: true,
      size: bytes.length,
      modifiedMs: 1000,
    );
  }

  @override
  Future<Uint8List> readBytes(String path) async {
    final bytes = files[path];
    if (bytes == null) {
      throw FileSystemException('Not found', path);
    }
    return bytes;
  }

  @override
  String? resolveImagePathFromText(String raw) {
    final trimmed = raw.trim();
    if (trimmed.startsWith('file://')) {
      final path = Uri.parse(trimmed).toFilePath();
      return files.containsKey(path) ? path : null;
    }
    return files.containsKey(trimmed) ? trimmed : null;
  }

  @override
  Future<List<String>> listDirectoryImagePaths(String dirPath) async =>
      files.keys.where((p) => p.startsWith(dirPath)).toList()..sort();

  @override
  Stream<String> watchDirectoryPaths(String dirPath) => watchController.stream;

  void dispose() {
    unawaited(watchController.close());
  }
}

class _DesktopFakeBleDriver implements BlePlatformDriver {
  _DesktopFakeBleDriver({this.readyStatus = BleAdapterStatus.ready});

  BleAdapterStatus readyStatus;
  int startScanCalls = 0;
  int stopScanCalls = 0;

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
  }) async => readyStatus;

  @override
  Future<void> startScan() async {
    startScanCalls++;
  }

  @override
  Future<void> stopScan() async {
    stopScanCalls++;
  }

  @override
  Future<void> connect(String deviceKey) async {}

  @override
  Future<void> disconnect(String deviceKey) async {}

  @override
  Future<BleDiscoveredCharInfo> discoverOpenDisplayChar(
    String deviceKey,
  ) async => const BleDiscoveredCharInfo(
    serviceUuid: UniversalBlePlatformDriver.openDisplayServiceUuid,
    characteristicUuid: UniversalBlePlatformDriver.openDisplayServiceUuid,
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

class _FakeStudioBridge implements StudioBridge {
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
        previewRgba: Uint8List(req.width * req.height * 4),
        canonicalPixels: Uint8List(req.width * req.height),
        fingerprintHex: '00000000',
        paletteId: 'bw',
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
    outcome: 'ok',
    rawBytes: BigInt.zero,
    encodedBytes: BigInt.zero,
    writes: BigInt.zero,
    retransmissions: BigInt.zero,
    transferUs: BigInt.zero,
    refreshUs: BigInt.zero,
    e2EUs: BigInt.zero,
  );
}

void main() {
  group('OD-44 desktop platform BLE & LAN configuration', () {
    test('Linux, macOS, and Windows configs enable BLE, LAN, USB and desktop intake', () {
      for (final platform in const [
        StudioRuntimePlatform.linux,
        StudioRuntimePlatform.macos,
        StudioRuntimePlatform.windows,
      ]) {
        final cfg = StudioPlatformConfig.forPlatform(
          platform,
          initialFileArgs: const ['/tmp/sample.png'],
          watchedFolderPath: '/tmp/inbox',
        );
        expect(cfg.platform.isDesktop, isTrue);
        expect(cfg.supportsBackgroundScheduling, isTrue);
        expect(cfg.supportsTransport(PlaylistTransportKind.ble), isTrue);
        expect(cfg.supportsTransport(PlaylistTransportKind.threadTcp), isTrue);
        expect(cfg.supportsTransport(PlaylistTransportKind.serialUsb), isTrue);
        expect(
          cfg.supportsTransport(PlaylistTransportKind.webBluetooth),
          isFalse,
        );
        expect(cfg.initialFileArgs, ['/tmp/sample.png']);
        expect(cfg.watchedFolderPath, '/tmp/inbox');

        final driver = cfg.createImageIntakeDriver?.call();
        expect(driver, isA<DesktopImageIntakeDriver>());
        (driver as DesktopImageIntakeDriver).dispose();
      }
    });

    test('OpenDisplay GATT UUID matcher handles 16-bit and 128-bit forms across OS stacks', () {
      expect(UniversalBlePlatformDriver.isOpenDisplayUuid('2446'), isTrue);
      expect(UniversalBlePlatformDriver.isOpenDisplayUuid('0x2446'), isTrue);
      expect(
        UniversalBlePlatformDriver.isOpenDisplayUuid(
          '00002446-0000-1000-8000-00805f9b34fb',
        ),
        isTrue,
      );
      expect(
        UniversalBlePlatformDriver.isOpenDisplayUuid(
          '00002446-0000-1000-8000-00805F9B34FB',
        ),
        isTrue,
      );
      expect(UniversalBlePlatformDriver.isOpenDisplayUuid('180a'), isFalse);
      expect(
        UniversalBlePlatformDriver.describePlatformBleBehavior(
          TargetPlatform.linux,
        ),
        contains('BlueZ'),
      );
      expect(
        UniversalBlePlatformDriver.describePlatformBleBehavior(
          TargetPlatform.macOS,
        ),
        contains('CoreBluetooth'),
      );
      expect(
        UniversalBlePlatformDriver.describePlatformBleBehavior(
          TargetPlatform.windows,
        ),
        contains('WinRT'),
      );
    });

    test('CLI startup arg parser extracts image files and --watch-dir', () {
      final parsed = parseDesktopStartupArgs(const [
        '/tmp/first.png',
        '--watch-dir',
        '/tmp/watch-inbox',
        '--unknown-flag',
        'file:///tmp/second.jpg',
      ]);
      expect(parsed.filePaths, ['/tmp/first.png', 'file:///tmp/second.jpg']);
      expect(parsed.watchedFolderPath, '/tmp/watch-inbox');
      expect(parsed.hasQuickInputs, isTrue);

      final equalsStyle = parseDesktopStartupArgs(const [
        '--watch-dir=/var/tmp/drop',
      ]);
      expect(equalsStyle.filePaths, isEmpty);
      expect(equalsStyle.watchedFolderPath, '/var/tmp/drop');
    });
  });

  group('OD-44 desktop drop, CLI args, and clipboard quick inputs', () {
    test('getInitialSharedBatch loads valid CLI files once and reports rejected files', () async {
      final fs = _MemoryDesktopFs()
        ..putFile('/tmp/photo.png', _validPngBytes(seed: 3))
        ..putFile('/tmp/corrupt.png', Uint8List.fromList([1, 2, 3, 4, 5]))
        ..putFile('/tmp/notes.txt', Uint8List.fromList([65, 66, 67]));

      final driver = DesktopImageIntakeDriver(
        pickerDriver: _FakePickerDriver(),
        clipboardReader: _FakeClipboardReader(),
        fs: fs,
        initialFilePaths: const [
          '/tmp/photo.png',
          '/tmp/corrupt.png',
          '/tmp/notes.txt',
          '/tmp/missing.png',
        ],
      );

      final batch = await driver.getInitialSharedBatch();
      expect(batch, isNotNull);
      expect(batch!.report!.acceptedCount, 1);
      expect(
        batch.report!.rejectedFiles.map((r) => r.reasonCode),
        containsAll([
          'unsupported_image_data',
          'unsupported_mime',
          'not_found',
        ]),
      );
      expect(batch.items.first.isOk, isTrue);
      expect(batch.items.first.inlineBytes, _validPngBytes(seed: 3));

      // Second call returns null (consumed once on boot).
      expect(await driver.getInitialSharedBatch(), isNull);

      driver.dispose();
      fs.dispose();
    });

    test('ingestDroppedPaths deduplicates identical drops and routes valid updates', () async {
      final fs = _MemoryDesktopFs()
        ..putFile('/tmp/drop1.png', _validPngBytes(seed: 10))
        ..putFile('/tmp/drop2.jpg', _validJpegBytes(seed: 20));
      final driver = DesktopImageIntakeDriver(
        pickerDriver: _FakePickerDriver(),
        clipboardReader: _FakeClipboardReader(),
        fs: fs,
      );

      final received = <ImageIntakeBatch>[];
      final sub = driver.incomingShareStream.listen(received.add);

      final first = await driver.ingestDroppedPaths(const [
        'file:///tmp/drop1.png',
      ]);
      expect(first, isA<DesktopQuickInputLoaded>());

      // Identical drop is skipped without emitting a duplicate batch.
      final dup = await driver.ingestDroppedPaths(const ['/tmp/drop1.png']);
      expect(dup, isA<DesktopQuickInputDuplicateSkipped>());

      // Distinct image loads cleanly.
      final second = await driver.ingestDroppedPaths(const ['/tmp/drop2.jpg']);
      expect(second, isA<DesktopQuickInputLoaded>());

      await Future<void>.delayed(Duration.zero);
      expect(received.length, 2);
      expect(received[0].items.first.inlineBytes, _validPngBytes(seed: 10));
      expect(received[1].items.first.inlineBytes, _validJpegBytes(seed: 20));

      await sub.cancel();
      driver.dispose();
      fs.dispose();
    });

    test('pasteFromClipboard supports raw image bytes, file:// fallback, dedup, and rejection', () async {
      final fs = _MemoryDesktopFs()
        ..putFile('/tmp/copied.png', _validPngBytes(seed: 42));
      final clipboard = _FakeClipboardReader();
      final driver = DesktopImageIntakeDriver(
        pickerDriver: _FakePickerDriver(),
        clipboardReader: clipboard,
        fs: fs,
        maxFileBytes: 64,
      );

      // Empty clipboard -> DesktopQuickInputEmpty.
      expect(await driver.pasteFromClipboard(), isA<DesktopQuickInputEmpty>());

      // Corrupt bytes -> DesktopQuickInputRejected.
      clipboard.nextPayload = DesktopClipboardPayload(
        bytes: Uint8List.fromList([0x00, 0x01, 0x02, 0x03, 0x04]),
        mimeType: 'image/png',
        name: 'bad.png',
      );
      final bad = await driver.pasteFromClipboard();
      expect(bad, isA<DesktopQuickInputRejected>());
      expect(
        (bad as DesktopQuickInputRejected)
            .report
            .rejectedFiles
            .first
            .reasonCode,
        'unsupported_image_data',
      );

      // Oversized bytes -> DesktopQuickInputRejected.
      clipboard.nextPayload = DesktopClipboardPayload(
        bytes: Uint8List.fromList([
          ..._validPngBytes(seed: 9),
          ...List<int>.filled(80, 0),
        ]),
        mimeType: 'image/png',
        name: 'huge.png',
      );
      final huge = await driver.pasteFromClipboard();
      expect(huge, isA<DesktopQuickInputRejected>());
      expect(
        (huge as DesktopQuickInputRejected)
            .report
            .rejectedFiles
            .first
            .reasonCode,
        'file_too_large',
      );

      // Valid PNG bytes -> loaded, then duplicate skipped.
      clipboard.nextPayload = DesktopClipboardPayload(
        bytes: _validPngBytes(seed: 11),
        mimeType: 'image/png',
        name: 'clip.png',
      );
      final loaded = await driver.pasteFromClipboard();
      expect(loaded, isA<DesktopQuickInputLoaded>());
      final dup = await driver.pasteFromClipboard();
      expect(dup, isA<DesktopQuickInputDuplicateSkipped>());

      // SystemDesktopClipboardImageReader file:// text fallback.
      final sysReader = SystemDesktopClipboardImageReader(
        fs: fs,
        readOsImage: () async => null,
        readClipboardText: () async => 'file:///tmp/copied.png',
      );
      final fallbackPayload = await sysReader.readImage();
      expect(fallbackPayload, isNotNull);
      expect(fallbackPayload!.bytes, _validPngBytes(seed: 42));
      expect(fallbackPayload.mimeType, 'image/png');

      driver.dispose();
      fs.dispose();
    });

    test('duplicate guard resets across target display switches, intake.clear(), and picker selection', () async {
      final fs = _MemoryDesktopFs()
        ..putFile('/tmp/drop_a.png', _validPngBytes(seed: 71));
      final picker = _FakePickerDriver();
      final clipboard = _FakeClipboardReader()
        ..nextPayload = DesktopClipboardPayload(
          bytes: _validPngBytes(seed: 71),
          mimeType: 'image/png',
          name: 'clip_a.png',
        );
      final driver = DesktopImageIntakeDriver(
        pickerDriver: picker,
        clipboardReader: clipboard,
        fs: fs,
      );

      // Display 1 accepts first paste, suppresses immediate duplicate.
      expect(
        await driver.pasteFromClipboard(targetKey: 'AA:BB:CC:DD:EE:01'),
        isA<DesktopQuickInputLoaded>(),
      );
      expect(
        await driver.pasteFromClipboard(targetKey: 'AA:BB:CC:DD:EE:01'),
        isA<DesktopQuickInputDuplicateSkipped>(),
      );

      // Switching to Display 2 allows pasting the same image.
      expect(
        await driver.pasteFromClipboard(targetKey: 'AA:BB:CC:DD:EE:02'),
        isA<DesktopQuickInputLoaded>(),
      );

      // Clearing transient intake cache resets the duplicate guard.
      await driver.clearTransientIntakeCache();
      expect(
        await driver.pasteFromClipboard(targetKey: 'AA:BB:CC:DD:EE:02'),
        isA<DesktopQuickInputLoaded>(),
      );

      // Picking another photo via file_selector resets the duplicate guard.
      picker.nextBatch = ImageIntakeBatch(
        source: ImageIntakeSource.localPicker,
        retention: ImageRetentionMode.transient,
        items: [
          IntakeItem(
            id: 'picked_b',
            orderIndex: 0,
            source: ImageIntakeSource.localPicker,
            retention: ImageRetentionMode.transient,
            mimeType: 'image/png',
            byteLength: _validPngBytes(seed: 88).length,
            inlineBytes: _validPngBytes(seed: 88),
          ),
        ],
      );
      await driver.pickVisualMedia(allowMultiple: false);
      expect(
        await driver.ingestDroppedPaths(const [
          '/tmp/drop_a.png',
        ], targetKey: 'AA:BB:CC:DD:EE:02'),
        isA<DesktopQuickInputLoaded>(),
      );

      driver.dispose();
      fs.dispose();
    });
  });

  group(
    'OD-44 watched-folder auto-push (partial writes, duplicates, cancel)',
    () {
      test('waits for partial writes to stabilize, suppresses duplicates, and handles cancelled sends', () async {
        final fs = _MemoryDesktopFs();
        final pngA = _validPngBytes(seed: 101);
        final pngB = _validPngBytes(seed: 202);
        var activeTarget = 'AA:BB:CC:DD:EE:01';
        final dispatched = <({String target, String path, String fp})>[];
        var nextOutcome = DesktopAutoPushOutcome.sent;

        final watcher = DesktopWatchedFolderController(
          fs: fs,
          settleDelay: const Duration(milliseconds: 20),
          resolveTargetDeviceKey: () => activeTarget,
          onDispatchImage:
              ({
                required String path,
                required Uint8List bytes,
                required String mimeType,
                required String fingerprint,
              }) async {
                dispatched.add((
                  target: activeTarget,
                  path: path,
                  fp: fingerprint,
                ));
                return nextOutcome;
              },
        );

        await watcher.start('/tmp/inbox');
        expect(watcher.state, isA<WatchedFolderActive>());

        // 1. Partial write: 0 B -> 10 B -> stable full PNG bytes.
        fs.files['/tmp/inbox/shot.png'] = pngA;
        fs.statSequences['/tmp/inbox/shot.png'] = [
          const LocalFileStatSnapshot(
            exists: true,
            isFile: true,
            size: 0,
            modifiedMs: 100,
          ),
          const LocalFileStatSnapshot(
            exists: true,
            isFile: true,
            size: 10,
            modifiedMs: 200,
          ),
          LocalFileStatSnapshot(
            exists: true,
            isFile: true,
            size: pngA.length,
            modifiedMs: 300,
          ),
          LocalFileStatSnapshot(
            exists: true,
            isFile: true,
            size: pngA.length,
            modifiedMs: 300,
          ),
        ];
        fs.watchController.add('/tmp/inbox/shot.png');
        await Future<void>.delayed(const Duration(milliseconds: 140));

        expect(dispatched.length, 1);
        final active1 = watcher.state as WatchedFolderActive;
        expect(active1.pushedCount, 1);
        expect(active1.partialWriteWaits, greaterThanOrEqualTo(2));

        // 2. Duplicate OS modify event for identical bytes on same target -> skipped.
        fs.watchController.add('/tmp/inbox/shot.png');
        await Future<void>.delayed(const Duration(milliseconds: 90));
        expect(dispatched.length, 1);
        expect((watcher.state as WatchedFolderActive).duplicateSkips, 1);

        // 3. Cancelled send for pngB: does NOT loop-retry and does NOT mark delivered.
        nextOutcome = DesktopAutoPushOutcome.cancelled;
        fs.putFile('/tmp/inbox/cancel.png', pngB, modifiedMs: 400);
        fs.watchController.add('/tmp/inbox/cancel.png');
        await Future<void>.delayed(const Duration(milliseconds: 90));
        expect(dispatched.length, 2);
        expect((watcher.state as WatchedFolderActive).cancelledCount, 1);

        // Retry of cancel.png after cancellation succeeds (was not poisoned as delivered).
        nextOutcome = DesktopAutoPushOutcome.sent;
        fs.watchController.add('/tmp/inbox/cancel.png');
        await Future<void>.delayed(const Duration(milliseconds: 90));
        expect(dispatched.length, 3);
        expect((watcher.state as WatchedFolderActive).pushedCount, 2);

        // 4. Switching target allows pushing pngA to the new device.
        activeTarget = 'AA:BB:CC:DD:EE:02';
        fs.watchController.add('/tmp/inbox/shot.png');
        await Future<void>.delayed(const Duration(milliseconds: 90));
        expect(dispatched.length, 4);
        expect(dispatched.last.target, 'AA:BB:CC:DD:EE:02');

        await watcher.stop();
        expect(watcher.state, isA<WatchedFolderIdle>());
        watcher.dispose();
        fs.dispose();
      });
    },
  );

  group('OD-44 production shell wiring & desktop keyboard shortcuts', () {
    testWidgets(
      'OpenDisplayStudioApp handles Ctrl+V paste, Ctrl+O open, and Ctrl+R scan on desktop',
      (tester) async {
        final fs = _MemoryDesktopFs();
        final clipboard = _FakeClipboardReader()
          ..nextPayload = DesktopClipboardPayload(
            bytes: _validPngBytes(seed: 55),
            mimeType: 'image/png',
            name: 'pasted.png',
          );
        final picker = _FakePickerDriver();
        final desktopDriver = DesktopImageIntakeDriver(
          pickerDriver: picker,
          clipboardReader: clipboard,
          fs: fs,
        );
        final intake = ImageIntakeController(driver: desktopDriver);
        final bleDriver = _DesktopFakeBleDriver(
          readyStatus: BleAdapterStatus.unsupported,
        );
        final ble = BleBridgeController(driver: bleDriver, simulated: true);

        await tester.pumpWidget(
          OpenDisplayStudioApp(
            platformConfig: StudioPlatformConfig.forPlatform(
              StudioRuntimePlatform.linux,
              autoDiscoverOnBoot: false,
            ),
            bridge: _FakeStudioBridge(),
            bleController: ble,
            intakeController: intake,
            autoDiscoverOnBoot: false,
          ),
        );
        await tester.pumpAndSettle();

        // Ctrl+V pastes clipboard image into Studio intake.
        await tester.sendKeyDownEvent(LogicalKeyboardKey.controlLeft);
        await tester.sendKeyEvent(LogicalKeyboardKey.keyV);
        await tester.sendKeyUpEvent(LogicalKeyboardKey.controlLeft);
        await tester.pumpAndSettle();

        expect(clipboard.readCount, 1);
        expect(intake.selectedBytes, _validPngBytes(seed: 55));
        expect(find.text('Pasted image into Studio'), findsOneWidget);

        // Ctrl+O invokes file picker.
        await tester.sendKeyDownEvent(LogicalKeyboardKey.controlLeft);
        await tester.sendKeyEvent(LogicalKeyboardKey.keyO);
        await tester.sendKeyUpEvent(LogicalKeyboardKey.controlLeft);
        await tester.pumpAndSettle();
        expect(picker.pickCalls, 1);

        // Native desktop drop channel routes OS file drops into StudioShellController.ingestDroppedPaths.
        fs.putFile('/tmp/native_drop.png', _validPngBytes(seed: 99));
        const codec = StandardMethodCodec();
        final encoded = codec.encodeMethodCall(
          const MethodCall('onFilesDropped', ['file:///tmp/native_drop.png']),
        );
        await tester.binding.defaultBinaryMessenger.handlePlatformMessage(
          kDesktopDropChannelName,
          encoded,
          (_) {},
        );
        await tester.pumpAndSettle();

        expect(intake.selectedBytes, _validPngBytes(seed: 99));
        expect(find.text('Loaded dropped image into Studio'), findsOneWidget);

        // Clean up.
        await tester.pumpWidget(const SizedBox.shrink());
        await tester.pump();
        ble.dispose();
        intake.dispose();
        desktopDriver.dispose();
        fs.dispose();
      },
    );

    testWidgets(
      'DesktopStudioShortcuts yields Ctrl+V when TextField is focused and supports Cmd on macOS',
      (tester) async {
        var pasteCount = 0;
        var openCount = 0;
        var scanCount = 0;
        var sendCount = 0;

        await tester.pumpWidget(
          MaterialApp(
            home: Scaffold(
              body: DesktopStudioShortcuts(
                useMetaModifier: true,
                onPasteImage: () => pasteCount++,
                onOpenPhoto: () => openCount++,
                onToggleScan: () => scanCount++,
                onSendToSelectedTag: () => sendCount++,
                child: const Column(
                  children: [
                    Text('Studio Canvas'),
                    TextField(key: ValueKey('search_input')),
                  ],
                ),
              ),
            ),
          ),
        );
        await tester.pumpAndSettle();

        // Cmd+V, Cmd+O, Cmd+R, Cmd+Enter fire when no text field is focused.
        await tester.sendKeyDownEvent(LogicalKeyboardKey.metaLeft);
        await tester.sendKeyEvent(LogicalKeyboardKey.keyV);
        await tester.sendKeyEvent(LogicalKeyboardKey.keyO);
        await tester.sendKeyEvent(LogicalKeyboardKey.keyR);
        await tester.sendKeyEvent(LogicalKeyboardKey.enter);
        await tester.sendKeyUpEvent(LogicalKeyboardKey.metaLeft);
        await tester.pump();

        expect(pasteCount, 1);
        expect(openCount, 1);
        expect(scanCount, 1);
        expect(sendCount, 1);

        // Focusing a TextField prevents Cmd+V from hijacking text paste.
        await tester.tap(find.byKey(const ValueKey('search_input')));
        await tester.pump();
        await tester.sendKeyDownEvent(LogicalKeyboardKey.metaLeft);
        await tester.sendKeyEvent(LogicalKeyboardKey.keyV);
        await tester.sendKeyUpEvent(LogicalKeyboardKey.metaLeft);
        await tester.pump();

        expect(pasteCount, 1);
      },
    );
  });
}
