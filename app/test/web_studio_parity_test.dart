import 'dart:async';
import 'dart:convert';
import 'dart:typed_data';
import 'dart:ui' as ui;

import 'package:flutter_test/flutter_test.dart';
import 'package:opendisplay_studio/src/ble/universal_ble_adapter.dart';
import 'package:opendisplay_studio/src/bridge/studio_prefs_controller.dart';
import 'package:opendisplay_studio/src/bridge/web_storage_adapters.dart';
import 'package:opendisplay_studio/src/gallery/gallery_asset_store.dart';
import 'package:opendisplay_studio/src/gallery/gallery_settings.dart';
import 'package:opendisplay_studio/src/gallery/web_indexed_db_stores.dart';
import 'package:opendisplay_studio/src/intake/image_intake.dart';
import 'package:opendisplay_studio/src/intake/web_firmware_picker.dart';
import 'package:opendisplay_studio/src/intake/web_image_intake_driver.dart';
import 'package:opendisplay_studio/src/platform/studio_platform_config.dart';
import 'package:opendisplay_studio/src/platform/web_capabilities.dart';
import 'package:opendisplay_studio/src/platform/web_indexed_db.dart';
import 'package:opendisplay_studio/src/rust/prefs.dart' as frb_prefs;
import 'package:opendisplay_studio/src/shell/last_sent_preview_store.dart';
import 'package:opendisplay_studio/src/shell/studio_playlist_host.dart';

class _FakeWebImagePickerBridge implements WebImagePickerBridge {
  List<WebPickedImageFile> nextPickResult = const [];
  bool? lastAllowMultiple;
  int? lastMaxItems;
  bool disposed = false;

  final StreamController<List<WebPickedImageFile>> _dropController =
      StreamController<List<WebPickedImageFile>>.broadcast();

  void emitDropOrPaste(List<WebPickedImageFile> files) {
    _dropController.add(files);
  }

  @override
  Stream<List<WebPickedImageFile>> get droppedOrPastedImages =>
      _dropController.stream;

  @override
  Future<List<WebPickedImageFile>> pickImageFiles({
    required bool allowMultiple,
    required int maxItems,
  }) async {
    lastAllowMultiple = allowMultiple;
    lastMaxItems = maxItems;
    return nextPickResult;
  }

  @override
  void dispose() {
    disposed = true;
    unawaited(_dropController.close());
  }
}

class _FakeBleDriver implements BlePlatformDriver {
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

void _fakeRgbaDecoder(
  Uint8List pixels,
  int width,
  int height,
  void Function(ui.Image image) onDecoded,
) {
  final recorder = ui.PictureRecorder();
  final canvas = ui.Canvas(recorder);
  canvas.drawRect(
    ui.Rect.fromLTWH(0, 0, width.toDouble(), height.toDouble()),
    ui.Paint(),
  );
  final picture = recorder.endRecording();
  unawaited(
    picture.toImage(width, height).then((img) {
      picture.dispose();
      onDecoded(img);
    }),
  );
}

void main() {
  TestWidgetsFlutterBinding.ensureInitialized();

  group('OD-202 Web Bluetooth scan filter & platform config', () {
    test(
      'UniversalBlePlatformDriver builds Chromium Web ScanFilter & WebOptions',
      () {
        final filter = UniversalBlePlatformDriver.buildWebScanFilter();
        expect(
          filter.withServices,
          equals(const ['00002446-0000-1000-8000-00805f9b34fb']),
        );

        final config = UniversalBlePlatformDriver.buildWebPlatformConfig();
        expect(config.web, isNotNull);
        expect(
          config.web!.optionalServices,
          containsAll(const [
            '00002446-0000-1000-8000-00805f9b34fb',
            '8d53dc1d-1db7-4cd3-868b-8a527460aa84',
          ]),
        );
        expect(config.web!.optionalManufacturerData, equals(const [0x2446]));
      },
    );

    test('StudioPlatformConfig.forPlatform(web) wires WebImageIntakeDriver and user-gesture scan', () {
      final webCfg = StudioPlatformConfig.forPlatform(
        StudioRuntimePlatform.web,
        webBluetoothAvailable: true,
      );
      expect(webCfg.autoDiscoverOnBoot, isFalse);
      expect(webCfg.webBluetoothAvailable, isTrue);
      expect(
        webCfg.supportsTransport(PlaylistTransportKind.webBluetooth),
        isTrue,
      );
      expect(
        webCfg.transportOf(PlaylistTransportKind.webBluetooth)?.support,
        TransportSupportState.foregroundOnly,
      );
      final driver = webCfg.createImageIntakeDriver?.call();
      expect(driver, isA<WebImageIntakeDriver>());
      (driver as WebImageIntakeDriver).dispose();
    });

    test('WebRuntimeCapabilities reports clear guidance for insecure vs unsupported browsers', () {
      const insecure = WebRuntimeCapabilities(
        bluetooth: WebBluetoothAvailability.insecureContext,
        isSecureContext: false,
        indexedDbAvailable: true,
        wakeLockAvailable: false,
      );
      expect(insecure.webBluetoothAvailable, isFalse);
      expect(insecure.bluetoothLimitationReason, contains('HTTPS'));

      const unsupported = WebRuntimeCapabilities(
        bluetooth: WebBluetoothAvailability.unsupportedBrowser,
        isSecureContext: true,
        indexedDbAvailable: true,
        wakeLockAvailable: false,
      );
      expect(unsupported.webBluetoothAvailable, isFalse);
      expect(unsupported.bluetoothLimitationReason, contains('Chrome'));
    });
  });

  group('OD-202 WebImageIntakeDriver (picker, multi-select, drop/paste)', () {
    test(
      'picks multiple images, enforces maxItems, and flags empty files',
      () async {
        final bridge = _FakeWebImagePickerBridge();
        final driver = WebImageIntakeDriver(
          bridge: bridge,
          clock: () => DateTime.utc(2026, 12, 29, 4, 0, 0),
        );
        addTearDown(driver.dispose);

        bridge.nextPickResult = [
          WebPickedImageFile(
            name: 'a.png',
            mimeType: 'image/png',
            bytes: Uint8List.fromList([1, 2, 3, 4]),
          ),
          WebPickedImageFile(
            name: 'empty.jpg',
            mimeType: 'image/jpeg',
            bytes: Uint8List(0),
          ),
          WebPickedImageFile(
            name: 'c.webp',
            mimeType: 'image/webp',
            bytes: Uint8List.fromList([9, 8]),
          ),
        ];

        final batch = await driver.pickVisualMedia(
          allowMultiple: true,
          maxItems: 2,
          retention: ImageRetentionMode.playlist,
        );
        expect(bridge.lastAllowMultiple, isTrue);
        expect(bridge.lastMaxItems, 2);
        expect(batch, isNotNull);
        expect(batch!.items, hasLength(2));
        expect(batch.items[0].isOk, isTrue);
        expect(batch.items[0].orderIndex, 0);
        expect(
          await driver.readItemBytes(batch.items[0]),
          equals([1, 2, 3, 4]),
        );
        expect(batch.items[1].isOk, isFalse);
        expect(batch.items[1].errorCode, 'empty_file');

        // Cancelled pick returns null cleanly.
        bridge.nextPickResult = const [];
        expect(await driver.pickVisualMedia(allowMultiple: false), isNull);
      },
    );

    test(
      'emits drag-and-drop and clipboard paste batches on incomingShareStream',
      () async {
        final bridge = _FakeWebImagePickerBridge();
        final driver = WebImageIntakeDriver(bridge: bridge);
        addTearDown(driver.dispose);

        final received = <ImageIntakeBatch>[];
        final sub = driver.incomingShareStream.listen(received.add);
        addTearDown(sub.cancel);

        bridge.emitDropOrPaste([
          WebPickedImageFile(
            name: 'pasted.png',
            mimeType: 'image/png',
            bytes: Uint8List.fromList([10, 20]),
          ),
        ]);
        bridge.emitDropOrPaste([
          WebPickedImageFile(
            name: 'drop1.png',
            mimeType: 'image/png',
            bytes: Uint8List.fromList([1]),
          ),
          WebPickedImageFile(
            name: 'drop2.jpg',
            mimeType: 'image/jpeg',
            bytes: Uint8List.fromList([2, 3]),
          ),
        ]);
        await Future<void>.delayed(Duration.zero);

        expect(received, hasLength(2));
        expect(received[0].source, ImageIntakeSource.singleShare);
        expect(received[1].source, ImageIntakeSource.multipleShare);
        expect(received[1].items, hasLength(2));
      },
    );
  });

  group('OD-202 Web Firmware OTA file classification & Wake Lock', () {
    test('classifies .bin and .zip and rejects unsupported/empty files fail-closed', () async {
      expect(
        WebPickedFirmwareFile.classifyName('rodie-x4-v1.bin'),
        WebFirmwareFileKind.bin,
      );
      expect(
        WebPickedFirmwareFile.classifyName('nrf52-dfu.ZIP'),
        WebFirmwareFileKind.zip,
      );
      expect(
        WebPickedFirmwareFile.classifyName('notes.txt'),
        WebFirmwareFileKind.unsupported,
      );

      final validBin = WebPickedFirmwareFile(
        name: 'fw.bin',
        bytes: Uint8List.fromList([0x3d, 0xb8, 0xf3, 0x96]),
        kind: WebFirmwareFileKind.bin,
      );
      expect(validBin.isSupportedFormat, isTrue);

      final emptyBin = WebPickedFirmwareFile(
        name: 'empty.bin',
        bytes: Uint8List(0),
        kind: WebFirmwareFileKind.bin,
      );
      expect(emptyBin.isSupportedFormat, isFalse);

      final result = await runWithWebWakeLock(() async => 42);
      expect(result, 42);
    });
  });

  group('OD-202 IndexedDB browser persistence across reloads', () {
    test(
      'IndexedDbGalleryAssetStore persists blobs & refcounts across reload',
      () async {
        final kv = InMemoryWebBlobKvStore();
        final store1 = IndexedDbGalleryAssetStore(kvStore: kv);
        await store1.hydrate();

        final payload = Uint8List.fromList(
          List<int>.generate(1024, (i) => i & 0xFF),
        );
        store1.retainBytes(
          assetId: 'photo_1',
          bytes: payload,
          playlistId: 'pl_a',
          mimeType: 'image/jpeg',
        );
        store1.retainBytes(
          assetId: 'photo_1',
          bytes: payload,
          playlistId: 'pl_b',
          mimeType: 'image/jpeg',
        );
        await store1.flush();

        // Simulate browser reload with a brand-new store instance.
        final store2 = IndexedDbGalleryAssetStore(kvStore: kv);
        await store2.hydrate();
        expect(store2.retainedAssetIds, equals(['photo_1']));
        final loaded = await store2.loadAsset('photo_1');
        expect(loaded.isAvailable, isTrue);
        expect(loaded.bytes, equals(payload));

        // Releasing only pl_a keeps the blob alive for pl_b.
        expect(
          store2.releaseReference(assetId: 'photo_1', playlistId: 'pl_a'),
          isFalse,
        );
        await store2.flush();
        expect((await store2.loadAsset('photo_1')).isAvailable, isTrue);

        // Releasing pl_b purges the blob from IndexedDB.
        expect(
          store2.releaseReference(assetId: 'photo_1', playlistId: 'pl_b'),
          isTrue,
        );
        await store2.flush();

        final store3 = IndexedDbGalleryAssetStore(kvStore: kv);
        await store3.hydrate();
        expect(store3.retainedAssetIds, isEmpty);
        expect(store3.availabilityOf('photo_1'), AssetAvailability.missing);
      },
    );

    test(
      'IndexedDbPlaylistStateStore & StudioPlaylistHost survive browser reload',
      () async {
        final kv = InMemoryWebBlobKvStore();
        final webCfg = StudioPlatformConfig.forPlatform(
          StudioRuntimePlatform.web,
          webBluetoothAvailable: true,
        );
        final ble = BleBridgeController(
          driver: _FakeBleDriver(),
          simulated: true,
        );
        final intake = ImageIntakeController(
          driver: const NoopImageIntakeDriver(),
        );
        addTearDown(ble.dispose);
        addTearDown(intake.dispose);

        final host1 = StudioPlaylistHost(
          platformConfig: webCfg,
          ble: ble,
          intake: intake,
          webKvStore: kv,
        );
        await host1.warmDurableDataDir();
        final rt1 = host1.ensureRuntime();
        rt1.scheduler.assetStore.retainBytes(
          assetId: 'web_asset_1',
          bytes: Uint8List.fromList([7, 8, 9]),
          playlistId: StudioPlaylistHost.defaultPlaylistId,
        );
        final pl1 = rt1.scheduler.playlistOf(
          StudioPlaylistHost.defaultPlaylistId,
        )!;
        rt1.updatePlaylist(
          pl1.copyWith(
            assetIds: const ['web_asset_1'],
            interval: const Duration(minutes: 30),
            groupSettings: const ImageRenderOverrides(
              fitMode: 'contain',
              algorithm: 'atkinson',
            ),
          ),
        );
        await host1.flushWebStoresForTest();
        host1.dispose();

        // Simulate browser reload with a fresh StudioPlaylistHost.
        final host2 = StudioPlaylistHost(
          platformConfig: webCfg,
          ble: ble,
          intake: intake,
          webKvStore: kv,
        );
        addTearDown(host2.dispose);
        await host2.warmDurableDataDir();
        final rt2 = host2.ensureRuntime();
        final restored = rt2.scheduler.playlistOf(
          StudioPlaylistHost.defaultPlaylistId,
        );
        expect(restored, isNotNull);
        expect(restored!.assetIds, equals(const ['web_asset_1']));
        expect(restored.interval, const Duration(minutes: 30));
        expect(restored.groupSettings.algorithm, 'atkinson');

        final blob = await rt2.scheduler.assetStore.loadAsset('web_asset_1');
        expect(blob.isAvailable, isTrue);
        expect(blob.bytes, equals(const [7, 8, 9]));
      },
    );

    test('ensureRuntime() before warmDurableDataDir() does not clobber persisted IndexedDB playlist and merges pre-hydration assets', () async {
      final kv = InMemoryWebBlobKvStore();
      final webCfg = StudioPlatformConfig.forPlatform(
        StudioRuntimePlatform.web,
        webBluetoothAvailable: true,
      );
      final ble = BleBridgeController(
        driver: _FakeBleDriver(),
        simulated: true,
      );
      final intake = ImageIntakeController(
        driver: const NoopImageIntakeDriver(),
      );
      addTearDown(ble.dispose);
      addTearDown(intake.dispose);

      // First visit: ensureRuntime() called BEFORE warmDurableDataDir() on empty IDB.
      final host1 = StudioPlaylistHost(
        platformConfig: webCfg,
        ble: ble,
        intake: intake,
        webKvStore: kv,
      );
      final rt1 = host1.ensureRuntime();
      rt1.scheduler.assetStore.retainBytes(
        assetId: 'first_visit_photo',
        bytes: Uint8List.fromList([1, 2, 3]),
        playlistId: StudioPlaylistHost.defaultPlaylistId,
      );
      final pl1 = rt1.scheduler.playlistOf(
        StudioPlaylistHost.defaultPlaylistId,
      )!;
      rt1.updatePlaylist(
        pl1.copyWith(
          assetIds: const ['first_visit_photo'],
          interval: const Duration(minutes: 45),
        ),
      );
      await host1.warmDurableDataDir();
      await host1.flushWebStoresForTest();
      host1.dispose();

      // Second visit (reload): ensureRuntime() runs BEFORE warmDurableDataDir()
      // and adds a pre-hydration photo; persisted snapshot must NOT be clobbered!
      final host2 = StudioPlaylistHost(
        platformConfig: webCfg,
        ble: ble,
        intake: intake,
        webKvStore: kv,
      );
      addTearDown(host2.dispose);
      final rt2 = host2.ensureRuntime();
      rt2.scheduler.assetStore.retainBytes(
        assetId: 'pre_hydrate_photo',
        bytes: Uint8List.fromList([4, 5, 6]),
        playlistId: StudioPlaylistHost.defaultPlaylistId,
      );
      final pl2 = rt2.scheduler.playlistOf(
        StudioPlaylistHost.defaultPlaylistId,
      )!;
      rt2.updatePlaylist(pl2.copyWith(assetIds: const ['pre_hydrate_photo']));

      await host2.warmDurableDataDir();
      await host2.flushWebStoresForTest();

      final restored = rt2.scheduler.playlistOf(
        StudioPlaylistHost.defaultPlaylistId,
      )!;
      expect(restored.interval, const Duration(minutes: 45));
      expect(
        restored.assetIds,
        equals(const ['first_visit_photo', 'pre_hydrate_photo']),
      );
      expect(
        (await rt2.scheduler.assetStore.loadAsset('first_visit_photo')).bytes,
        equals(const [1, 2, 3]),
      );
      expect(
        (await rt2.scheduler.assetStore.loadAsset('pre_hydrate_photo')).bytes,
        equals(const [4, 5, 6]),
      );
    });

    test(
      'LastSentPreviewStore.forWeb persists uploaded previews across reload',
      () async {
        final kv = InMemoryWebBlobKvStore();
        final store1 = LastSentPreviewStore.forWeb(
          kvStore: kv,
          imageDecoder: _fakeRgbaDecoder,
        );
        addTearDown(store1.dispose);

        final rgba = Uint8List.fromList(List<int>.filled(4 * 4 * 4, 0xCC));
        await store1.recordSent(
          deviceKey: 'AA:BB:CC:DD:EE:FF',
          width: 4,
          height: 4,
          colorSchemeWire: 1,
          algorithm: 'dizzy',
          paletteId: 'bwr',
          fingerprintHex: 'deadbeef',
          previewRgba: rgba,
          sentAtMs: 1700000000000,
        );
        expect(store1.previewFor('AA:BB:CC:DD:EE:FF'), isNotNull);

        // Simulate reload.
        final store2 = LastSentPreviewStore.forWeb(
          kvStore: kv,
          imageDecoder: _fakeRgbaDecoder,
        );
        addTearDown(store2.dispose);
        await store2.loadAll();

        final restored = store2.previewFor('aa:bb:cc:dd:ee:ff');
        expect(restored, isNotNull);
        expect(restored!.width, 4);
        expect(restored.height, 4);
        expect(restored.paletteId, 'bwr');
      },
    );

    test('IndexedDbDeviceRegistryStore enforces CAS revisions and survives reload', () async {
      final kv = InMemoryWebBlobKvStore();
      final store1 = IndexedDbDeviceRegistryStore(kvStore: kv);
      expect(store1.isSessionOnly, isFalse);
      expect((await store1.load()).status, DeviceStoreStatus.absent);

      final rev1Json = jsonEncode({
        'schemaVersion': 2,
        'revision': 1,
        'devices': [],
      });
      final commit1 = await store1.commit(
        expectedRevision: 0,
        nextRevision: 1,
        json: rev1Json,
      );
      expect(commit1.committed, isTrue);

      // Stale writer with expectedRevision 0 must conflict without overwriting.
      final stale = await store1.commit(
        expectedRevision: 0,
        nextRevision: 1,
        json: jsonEncode({
          'schemaVersion': 2,
          'revision': 1,
          'devices': ['stale'],
        }),
      );
      expect(stale.committed, isFalse);
      expect(stale.conflict, isTrue);
      expect(stale.currentJson, rev1Json);

      // Reload restores committed snapshot.
      final store2 = IndexedDbDeviceRegistryStore(kvStore: kv);
      final loaded = await store2.load();
      expect(loaded.status, DeviceStoreStatus.ok);
      expect(loaded.rawJson, rev1Json);
    });

    test('StudioPrefsController.forWeb persists canonical StudioAppPrefs across reload', () async {
      final kv = InMemoryWebBlobKvStore();
      final ctrl1 = StudioPrefsController.forWeb(kvStore: kv);
      addTearDown(ctrl1.dispose);
      await ctrl1.load();
      expect(ctrl1.prefs.temperatureUnit, 'system');

      const updated = frb_prefs.StudioAppPrefs(
        temperatureUnit: 'f',
        clockFormat: '12h',
        defaultDitherMethod: 'dizzy',
        defaultDbsPasses: 4,
        defaultTonePreset: 'vivid',
        defaultFitMode: 'contain',
        showTelemetryCharts: false,
      );
      await ctrl1.update(updated);

      final ctrl2 = StudioPrefsController.forWeb(kvStore: kv);
      addTearDown(ctrl2.dispose);
      await ctrl2.load();
      expect(ctrl2.prefs.temperatureUnit, 'f');
      expect(ctrl2.prefs.clockFormat, '12h');
      expect(ctrl2.prefs.defaultDitherMethod, 'dizzy');
      expect(ctrl2.prefs.defaultDbsPasses, 4);
      expect(ctrl2.prefs.defaultTonePreset, 'vivid');
      expect(ctrl2.prefs.defaultFitMode, 'contain');
      expect(ctrl2.prefs.showTelemetryCharts, isFalse);
    });
  });
}
