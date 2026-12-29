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
import 'package:opendisplay_studio/src/gallery/playlist_models.dart';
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

    test(
      'FE-1: retainBytes uses atomic putBytesAndString after hydrate, stages '
      'pre-hydration retains without clobbering persisted manifest, and shares '
      'a single hydration future across concurrent callers',
      () async {
        final kv = _InstrumentedWebBlobKvStore();
        // Seed a persisted photo from a prior session.
        final seedStore = IndexedDbGalleryAssetStore(kvStore: kv);
        await seedStore.hydrate();
        seedStore.retainBytes(
          assetId: 'existing_photo',
          bytes: Uint8List.fromList([11, 22, 33]),
          playlistId: 'pl_main',
        );
        await seedStore.flush();
        expect(kv.atomicPutCount, 1);

        // Reload: pause the manifest read so we can race retainBytes + two
        // concurrent hydrate() calls against it.
        kv.resetCounters();
        final gate = Completer<void>();
        kv.getStringGate = gate;

        final store2 = IndexedDbGalleryAssetStore(kvStore: kv);
        final h1 = store2.hydrate();
        final h2 = store2.hydrate();

        // While hydrate() is suspended, retain a new photo. It must write ONLY
        // the blob and NEVER overwrite __manifest_v1__ before hydrate merges!
        store2.retainBytes(
          assetId: 'pre_hydrate_new',
          bytes: Uint8List.fromList([44, 55]),
          playlistId: 'pl_main',
        );
        await store2.flush();
        expect(kv.putStringKeys, isNot(contains('__manifest_v1__')));
        expect(kv.atomicPutCount, 0);

        // Release hydration gate; both callers share one getString read.
        gate.complete();
        await Future.wait([h1, h2]);
        await store2.flush();

        expect(kv.getStringCount, 1);
        expect(
          store2.retainedAssetIds,
          containsAll(const ['existing_photo', 'pre_hydrate_new']),
        );

        // Reload a third time to prove both photos survived in the merged manifest.
        kv.getStringGate = null;
        final store3 = IndexedDbGalleryAssetStore(kvStore: kv);
        await store3.hydrate();
        expect(
          store3.retainedAssetIds,
          containsAll(const ['existing_photo', 'pre_hydrate_new']),
        );
        expect(
          (await store3.loadAsset('existing_photo')).bytes,
          equals(const [11, 22, 33]),
        );
        expect(
          (await store3.loadAsset('pre_hydrate_new')).bytes,
          equals(const [44, 55]),
        );
      },
    );

    test('P1-9: concurrent browser tabs preserve each other\'s committed playlists and gallery assets via atomic read-modify-write', () async {
      final sharedKv = InMemoryWebBlobKvStore();

      // Seed initial state shared by both tabs.
      final seedAssets = IndexedDbGalleryAssetStore(kvStore: sharedKv);
      final seedPlaylists = IndexedDbPlaylistStateStore(kvStore: sharedKv);
      await seedAssets.hydrate();
      await seedPlaylists.hydrate();
      seedAssets.retainBytes(
        assetId: 'seed_img',
        bytes: Uint8List.fromList([1, 2, 3]),
        playlistId: 'pl_shared',
      );
      seedPlaylists.save(
        PlaylistSchedulerSnapshot(
          nextSlotId: 2,
          nextAttemptId: 2,
          lanes: const {},
          playlists: {
            'pl_shared': PlaylistDefinition(
              id: 'pl_shared',
              name: 'Shared',
              assetIds: const ['seed_img'],
              targetIds: const ['dev-1'],
              interval: const Duration(minutes: 15),
              playbackMode: PlaylistPlaybackMode.ordered,
              groupSettings: const ImageRenderOverrides(),
            ),
          },
        ),
      );
      await seedAssets.flush();
      await seedPlaylists.flush();

      // Tab A and Tab B both hydrate the same initial revision.
      final tabAAssets = IndexedDbGalleryAssetStore(kvStore: sharedKv);
      final tabAPlaylists = IndexedDbPlaylistStateStore(kvStore: sharedKv);
      final tabBAssets = IndexedDbGalleryAssetStore(kvStore: sharedKv);
      final tabBPlaylists = IndexedDbPlaylistStateStore(kvStore: sharedKv);

      await Future.wait([
        tabAAssets.hydrate(),
        tabAPlaylists.hydrate(),
        tabBAssets.hydrate(),
        tabBPlaylists.hydrate(),
      ]);

      // Tab A adds asset_a and playlist pl_a, and commits.
      tabAAssets.retainBytes(
        assetId: 'asset_a',
        bytes: Uint8List.fromList([10, 20, 30]),
        playlistId: 'pl_a',
      );
      final snapA = tabAPlaylists.load()!;
      tabAPlaylists.save(
        PlaylistSchedulerSnapshot(
          nextSlotId: 3,
          nextAttemptId: 3,
          lanes: snapA.lanes,
          playlists: {
            ...snapA.playlists,
            'pl_a': PlaylistDefinition(
              id: 'pl_a',
              name: 'Tab A Playlist',
              assetIds: const ['asset_a'],
              targetIds: const ['dev-1'],
              interval: const Duration(minutes: 10),
              playbackMode: PlaylistPlaybackMode.ordered,
              groupSettings: const ImageRenderOverrides(),
            ),
          },
        ),
      );
      await tabAAssets.flush();
      await tabAPlaylists.flush();

      // Tab B (still holding its stale hydrated view) adds asset_b and pl_b
      // and commits. Neither Tab A's asset nor playlist may be overwritten!
      tabBAssets.retainBytes(
        assetId: 'asset_b',
        bytes: Uint8List.fromList([40, 50, 60]),
        playlistId: 'pl_b',
      );
      final snapB = tabBPlaylists.load()!;
      tabBPlaylists.save(
        PlaylistSchedulerSnapshot(
          nextSlotId: 4,
          nextAttemptId: 4,
          lanes: snapB.lanes,
          playlists: {
            ...snapB.playlists,
            'pl_b': PlaylistDefinition(
              id: 'pl_b',
              name: 'Tab B Playlist',
              assetIds: const ['asset_b'],
              targetIds: const ['dev-2'],
              interval: const Duration(minutes: 20),
              playbackMode: PlaylistPlaybackMode.ordered,
              groupSettings: const ImageRenderOverrides(),
            ),
          },
        ),
      );
      await tabBAssets.flush();
      await tabBPlaylists.flush();

      // Reload in a fresh Tab C and verify ALL committed data survived!
      final reloadedAssets = IndexedDbGalleryAssetStore(kvStore: sharedKv);
      final reloadedPlaylists = IndexedDbPlaylistStateStore(kvStore: sharedKv);
      await reloadedAssets.hydrate();
      final merged = await reloadedPlaylists.hydrate();

      expect(
        reloadedAssets.retainedAssetIds,
        containsAll(const ['seed_img', 'asset_a', 'asset_b']),
      );
      expect(
        (await reloadedAssets.loadAsset('asset_a')).bytes,
        equals(const [10, 20, 30]),
      );
      expect(
        (await reloadedAssets.loadAsset('asset_b')).bytes,
        equals(const [40, 50, 60]),
      );
      expect(merged, isNotNull);
      expect(
        merged!.playlists.keys,
        containsAll(const ['pl_shared', 'pl_a', 'pl_b']),
      );
    });

    test('FE-1: WebKvStorageException on read quarantines StudioPlaylistHost '
        'without overwriting persisted data and recovers on retry', () async {
      final kv = _InstrumentedWebBlobKvStore();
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

      // Seed a persisted playlist.
      final seedHost = StudioPlaylistHost(
        platformConfig: webCfg,
        ble: ble,
        intake: intake,
        webKvStore: kv,
      );
      await seedHost.warmDurableDataDir();
      final seedRt = seedHost.ensureRuntime();
      seedRt.scheduler.assetStore.retainBytes(
        assetId: 'precious_photo',
        bytes: Uint8List.fromList([9, 8, 7]),
        playlistId: StudioPlaylistHost.defaultPlaylistId,
      );
      final seedPl = seedRt.scheduler.playlistOf(
        StudioPlaylistHost.defaultPlaylistId,
      )!;
      seedRt.updatePlaylist(
        seedPl.copyWith(
          assetIds: const ['precious_photo'],
          interval: const Duration(hours: 2),
        ),
      );
      await seedHost.flushWebStoresForTest();
      seedHost.dispose();

      // Reload while IndexedDB reads fail with WebKvStorageException.
      kv.resetCounters();
      kv.failReadsWith = const WebKvStorageException(
        operation: 'getString',
        storeName: StudioWebObjectStores.galleryAssets,
        message: 'Simulated IndexedDB read error',
      );

      final host2 = StudioPlaylistHost(
        platformConfig: webCfg,
        ble: ble,
        intake: intake,
        webKvStore: kv,
      );
      addTearDown(host2.dispose);
      final rt2 = host2.ensureRuntime();
      await host2.warmDurableDataDir();
      await host2.flushWebStoresForTest();

      // Must be quarantined with PlaylistPersistenceFailed and ZERO writes
      // clobbering the persisted snapshot!
      expect(host2.isStorageQuarantined, isTrue);
      expect(host2.storageError, isA<WebKvStorageException>());
      expect(host2.persistenceStatus.value, isA<PlaylistPersistenceFailed>());
      expect(kv.putStringKeys, isEmpty);

      // Clear fault and invoke retry callback -> recovers persisted playlist!
      kv.failReadsWith = null;
      final failed = host2.persistenceStatus.value as PlaylistPersistenceFailed;
      failed.retry();
      await Future<void>.delayed(Duration.zero);
      await host2.warmDurableDataDir();
      await host2.flushWebStoresForTest();

      expect(host2.isStorageQuarantined, isFalse);
      expect(host2.persistenceStatus.value, isA<PlaylistPersistenceSaved>());
      final recovered = rt2.scheduler.playlistOf(
        StudioPlaylistHost.defaultPlaylistId,
      )!;
      expect(recovered.assetIds, equals(const ['precious_photo']));
      expect(recovered.interval, const Duration(hours: 2));
    });
  });
}

class _InstrumentedWebBlobKvStore extends InMemoryWebBlobKvStore {
  int getStringCount = 0;
  int atomicPutCount = 0;
  final List<String> putStringKeys = [];
  Completer<void>? getStringGate;
  WebKvStorageException? failReadsWith;

  void resetCounters() {
    getStringCount = 0;
    atomicPutCount = 0;
    putStringKeys.clear();
  }

  @override
  Future<String?> getString(String storeName, String key) async {
    getStringCount++;
    final gate = getStringGate;
    if (gate != null && !gate.isCompleted) {
      await gate.future;
    }
    final err = failReadsWith;
    if (err != null) throw err;
    return super.getString(storeName, key);
  }

  @override
  Future<void> putString(String storeName, String key, String value) async {
    putStringKeys.add(key);
    return super.putString(storeName, key, value);
  }

  @override
  Future<void> putBytesAndString(
    String storeName, {
    required String bytesKey,
    required Uint8List bytes,
    required String stringKey,
    required String stringValue,
  }) async {
    atomicPutCount++;
    putStringKeys.add(stringKey);
    return super.putBytesAndString(
      storeName,
      bytesKey: bytesKey,
      bytes: bytes,
      stringKey: stringKey,
      stringValue: stringValue,
    );
  }

  @override
  Future<String?> updateStringAtomic(
    String storeName, {
    required String key,
    required WebKvAtomicMutation Function(String? current) transform,
  }) async {
    atomicPutCount++;
    putStringKeys.add(key);
    return super.updateStringAtomic(storeName, key: key, transform: transform);
  }
}
