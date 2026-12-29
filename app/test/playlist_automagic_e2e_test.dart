// ignore_for_file: deprecated_member_use
import 'dart:async';
import 'dart:io';
import 'dart:typed_data';

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:opendisplay_studio/src/ble/universal_ble_adapter.dart';
import 'package:opendisplay_studio/src/gallery/file_gallery_asset_store.dart';
import 'package:opendisplay_studio/src/gallery/gallery.dart';
import 'package:opendisplay_studio/src/intake/image_intake.dart';
import 'package:opendisplay_studio/src/shell/studio_playlist_host.dart';

import 'support/rust_mirror_store_test_helper.dart';

/// Minimal valid 1x1 PNG bytes so `Image.memory` decodes real thumbnails in
/// widget tests without errors.
final Uint8List _valid1x1Png = Uint8List.fromList(const [
  0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, // PNG signature
  0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52, // IHDR
  0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, // 1x1
  0x08, 0x02, 0x00, 0x00, 0x00, 0x90, 0x77, 0x53, 0xDE,
  0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, // IDAT
  0x08, 0xD7, 0x63, 0xF8, 0xCF, 0xC0, 0x00, 0x00,
  0x03, 0x01, 0x01, 0x00, 0x18, 0xDD, 0x8D, 0xB0,
  0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, // IEND
  0xAE, 0x42, 0x60, 0x82,
]);

class _FakeIntakeDriver implements ImageIntakeDriver {
  ImageIntakeBatch? nextBatch;
  bool lastAllowMultiple = false;
  ImageRetentionMode? lastRetention;

  final _shareController = StreamController<ImageIntakeBatch>.broadcast();

  @override
  Stream<ImageIntakeBatch> get incomingShareStream => _shareController.stream;

  @override
  Future<ImageIntakeBatch?> getInitialSharedBatch() async => null;

  @override
  Future<ImageIntakeBatch?> pickVisualMedia({
    required bool allowMultiple,
    int maxItems = 10,
    ImageRetentionMode retention = ImageRetentionMode.transient,
  }) async {
    lastAllowMultiple = allowMultiple;
    lastRetention = retention;
    return nextBatch;
  }

  @override
  Future<Uint8List> readItemBytes(IntakeItem item) async {
    if (item.inlineBytes != null) return item.inlineBytes!;
    return File(item.cachedPath!).readAsBytes();
  }

  @override
  Future<void> clearTransientIntakeCache() async {}

  void dispose() {
    _shareController.close();
  }
}

class _RecordingTransport implements PlaylistTransport {
  final List<PlaylistSendRequest> sent = [];
  TransportSendOutcome nextOutcome = TransportSendOutcome.refreshCompleted;

  @override
  Future<TransportSendOutcome> send(PlaylistSendRequest request) async {
    sent.add(request);
    return nextOutcome;
  }

  @override
  void cancel(int attemptId) {}
}

void main() {
  setUpAll(() async {
    await ensureTestRustLib();
  });

  group('Automagic Playlists end-to-end persistence, multi-pick & UI', () {
    test(
      'StudioPlaylistHost multi-picks photos, ignores cancelled pick without '
      're-adding prior Studio photo, syncs late-discovered displays, and '
      'persists full playlist definition + retained blobs across restart',
      () async {
        final tmpDir = Directory.systemTemp.createTempSync('od_playlist_e2e_');
        addTearDown(() {
          if (tmpDir.existsSync()) tmpDir.deleteSync(recursive: true);
        });
        final statePath = '${tmpDir.path}/playlist_schedule_v1.json';

        final driver = _FakeIntakeDriver();
        addTearDown(driver.dispose);
        final intake = ImageIntakeController(driver: driver);
        addTearDown(intake.dispose);
        final ble = BleBridgeController(
          driver: UniversalBlePlatformDriver(),
          simulated: true,
        );
        addTearDown(ble.dispose);

        // Pre-load a photo in Studio before opening Playlists so we prove
        // cancelling the playlist picker NEVER re-adds the old Studio photo.
        await intake.loadInMemoryImage(_valid1x1Png, id: 'studio-existing');

        final host1 = StudioPlaylistHost(
          platformConfig: StudioPlatformConfig.forPlatform(
            StudioRuntimePlatform.linux,
            playlistStatePath: statePath,
          ),
          ble: ble,
          intake: intake,
          useInMemoryStoresOverride: false,
        );
        addTearDown(host1.dispose);

        final runtime1 = host1.ensureRuntime();
        final initial = runtime1.scheduler.playlistOf(
          StudioPlaylistHost.defaultPlaylistId,
        )!;
        expect(initial.playbackMode, PlaylistPlaybackMode.ordered);
        expect(initial.targetIds, isEmpty);

        // 1) User cancels picker -> 0 photos added (prior Studio photo NOT added).
        driver.nextBatch = null;
        final cancelledCount = await host1.pickAndAddPhotos();
        expect(cancelledCount, 0);
        expect(driver.lastAllowMultiple, isTrue);
        expect(driver.lastRetention, ImageRetentionMode.playlist);
        expect(
          runtime1.scheduler
              .playlistOf(StudioPlaylistHost.defaultPlaylistId)!
              .assetIds,
          isEmpty,
        );

        // 2) User multi-picks 3 photos -> all 3 retained durably on disk.
        driver.nextBatch = ImageIntakeBatch(
          source: ImageIntakeSource.localPicker,
          retention: ImageRetentionMode.playlist,
          items: [
            for (var i = 0; i < 3; i++)
              IntakeItem(
                id: 'picked-$i',
                orderIndex: i,
                source: ImageIntakeSource.localPicker,
                retention: ImageRetentionMode.playlist,
                mimeType: 'image/png',
                cachedPath: null,
                byteLength: _valid1x1Png.length,
                inlineBytes: _valid1x1Png,
                errorCode: null,
                errorMessage: null,
              ),
          ],
        );
        final addedCount = await host1.pickAndAddPhotos();
        expect(addedCount, 3);
        final afterAdd = runtime1.scheduler.playlistOf(
          StudioPlaylistHost.defaultPlaylistId,
        )!;
        expect(afterAdd.assetIds.length, 3);

        // 3) Late display discovery -> synced with friendly name & auto-attached.
        await ble.loadRememberedDevices();
        var runtimeNotifications = 0;
        runtime1.addListener(() => runtimeNotifications++);
        ble.addLanEndpoint(
          host: '192.168.1.99',
          port: 2446,
          name: 'Living Room Frame',
        );
        await Future<void>.delayed(const Duration(milliseconds: 50));
        final afterDiscovery = runtime1.scheduler.playlistOf(
          StudioPlaylistHost.defaultPlaylistId,
        )!;
        expect(runtimeNotifications, greaterThan(0));
        expect(afterDiscovery.targetIds, contains('lan:192.168.1.99:2446'));
        expect(
          runtime1.scheduler
              .targetProfileOf('lan:192.168.1.99:2446')
              ?.displayName,
          'Living Room Frame',
        );

        // 4) Edit cadence to Daily (24h), mode to Shuffle, reorder photo 0->2.
        runtime1.updatePlaylist(
          afterDiscovery.copyWith(
            interval: const Duration(hours: 24),
            playbackMode: PlaylistPlaybackMode.shuffle,
          ),
        );
        final expectedOrderBefore = List<String>.of(afterAdd.assetIds);
        runtime1.reorderAsset(StudioPlaylistHost.defaultPlaylistId, 0, 2);
        final reordered = runtime1.scheduler
            .playlistOf(StudioPlaylistHost.defaultPlaylistId)!
            .assetIds;
        expect(reordered, [
          expectedOrderBefore[1],
          expectedOrderBefore[2],
          expectedOrderBefore[0],
        ]);
        host1.dispose();

        // 5) Cold restart with a brand new StudioPlaylistHost reading the same
        //    statePath & gallery_assets directory -> full definition & blobs restored!
        final host2 = StudioPlaylistHost(
          platformConfig: StudioPlatformConfig.forPlatform(
            StudioRuntimePlatform.linux,
            playlistStatePath: statePath,
          ),
          ble: ble,
          intake: intake,
          useInMemoryStoresOverride: false,
        );
        addTearDown(host2.dispose);

        final runtime2 = host2.ensureRuntime();
        final restored = runtime2.scheduler.playlistOf(
          StudioPlaylistHost.defaultPlaylistId,
        )!;
        expect(restored.interval, const Duration(hours: 24));
        expect(restored.playbackMode, PlaylistPlaybackMode.shuffle);
        expect(restored.targetIds, contains('lan:192.168.1.99:2446'));
        expect(restored.assetIds, reordered);

        // Every retained photo blob is readable from disk after restart.
        for (final id in restored.assetIds) {
          final loaded = await runtime2.scheduler.assetStore.loadAsset(id);
          expect(loaded.isAvailable, isTrue);
          expect(loaded.bytes, _valid1x1Png);
        }
      },
    );

    testWidgets(
      'PlaylistScheduleScreen supports target display toggling, Daily cadence, '
      'thumbnail rendering, reorder, remove, quick-send, and formatted errors',
      (tester) async {
        final tmpDir = Directory.systemTemp.createTempSync('od_playlist_ui_');
        addTearDown(() {
          if (tmpDir.existsSync()) tmpDir.deleteSync(recursive: true);
        });

        final clock = FakePlaylistClock(DateTime.utc(2026, 7, 1, 9, 0));
        final assetStore = FileGalleryAssetStore(
          directoryPath: '${tmpDir.path}/assets',
        );
        assetStore.retainBytes(
          assetId: 'photo-1',
          bytes: _valid1x1Png,
          playlistId: 'studio-default',
        );
        assetStore.retainBytes(
          assetId: 'photo-2',
          bytes: _valid1x1Png,
          playlistId: 'studio-default',
        );

        final transport = _RecordingTransport();
        final gate = RustTargetLeaseAdmissionGate();
        addTearDown(gate.dispose);
        final scheduler = PlaylistScheduler(
          clock: clock,
          assetStore: assetStore,
          transport: transport,
          stateStore: FilePlaylistStateStore(
            filePath: '${tmpDir.path}/state.json',
          ),
          admissionGate: gate,
          targetProfiles: const {
            'tag-living': TargetDisplayProfile(
              targetId: 'tag-living',
              displayName: 'Living Room Frame',
              width: 800,
              height: 480,
              colorSchemeWire: 5,
              supportsColor: true,
            ),
            'tag-desk': TargetDisplayProfile(
              targetId: 'tag-desk',
              displayName: 'Desk X4',
              width: 480,
              height: 800,
              colorSchemeWire: 0,
            ),
          },
        );

        final runtime = PlaylistRuntime(
          scheduler: scheduler,
          clock: clock,
          capabilities: StudioPlatformConfig.forPlatform(
            StudioRuntimePlatform.android,
            androidMirrorAvailable: true,
          ),
        );
        addTearDown(runtime.dispose);

        runtime.registerPlaylist(
          const PlaylistDefinition(
            id: 'studio-default',
            name: 'Automagic Frame',
            assetIds: ['photo-1', 'photo-2'],
            targetIds: [],
            interval: Duration(minutes: 15),
            playbackMode: PlaylistPlaybackMode.ordered,
          ),
        );

        var addPhotoCalls = 0;
        await tester.pumpWidget(
          MaterialApp(
            home: Scaffold(
              body: PlaylistScheduleScreen(
                runtime: runtime,
                playlistId: 'studio-default',
                onAddPhoto: () async {
                  addPhotoCalls++;
                },
              ),
            ),
          ),
        );
        await tester.pumpAndSettle();

        // Guidance banner shown when no target displays are selected yet.
        expect(
          find.byKey(const Key('playlist-guidance-banner')),
          findsOneWidget,
        );
        expect(find.text('Living Room Frame (800×480)'), findsOneWidget);
        expect(find.text('Desk X4 (480×800)'), findsOneWidget);

        // Toggle Living Room Frame ON via UI chip.
        await tester.tap(
          find.byKey(const Key('playlist-target-chip-tag-living')),
        );
        await tester.pumpAndSettle();
        expect(scheduler.playlistOf('studio-default')!.targetIds, [
          'tag-living',
        ]);
        expect(find.byKey(const Key('playlist-guidance-banner')), findsNothing);

        // Select Daily (24h) cadence.
        await tester.tap(find.byKey(const Key('playlist-interval-86400s')));
        await tester.pump();
        expect(
          scheduler.playlistOf('studio-default')!.interval,
          const Duration(hours: 24),
        );

        // Tap Add Photos button.
        await tester.scrollUntilVisible(
          find.byKey(const Key('playlist-add-photo-button')),
          150,
        );
        await tester.tap(find.byKey(const Key('playlist-add-photo-button')));
        await tester.pump();
        expect(addPhotoCalls, 1);

        // Quick-send photo-2 directly from thumbnail strip!
        await tester.ensureVisible(
          find.byKey(const Key('playlist-asset-send-photo-2')),
        );
        await tester.pumpAndSettle();
        await tester.tap(find.byKey(const Key('playlist-asset-send-photo-2')));
        for (var i = 0; i < 6 && transport.sent.isEmpty; i++) {
          await tester.runAsync(
            () => Future<void>.delayed(const Duration(milliseconds: 20)),
          );
          await tester.pump();
        }
        await tester.pumpAndSettle();
        expect(transport.sent.length, 1);
        expect(transport.sent.single.assetId, 'photo-2');
        expect(transport.sent.single.targetProfile.targetId, 'tag-living');

        // Reorder photo-2 earlier -> becomes index 0.
        await tester.ensureVisible(
          find.byKey(const Key('playlist-asset-left-photo-2')),
        );
        await tester.pumpAndSettle();
        await tester.tap(find.byKey(const Key('playlist-asset-left-photo-2')));
        await tester.pumpAndSettle();
        expect(scheduler.playlistOf('studio-default')!.assetIds, [
          'photo-2',
          'photo-1',
        ]);

        // Remove photo-1 -> deleted from playlist and FileGalleryAssetStore!
        await tester.ensureVisible(
          find.byKey(const Key('playlist-asset-remove-photo-1')),
        );
        await tester.pumpAndSettle();
        await tester.tap(
          find.byKey(const Key('playlist-asset-remove-photo-1')),
        );
        await tester.pumpAndSettle();
        expect(scheduler.playlistOf('studio-default')!.assetIds, ['photo-2']);
        expect(assetStore.availabilityOf('photo-1'), AssetAvailability.missing);

        // Verify friendly error formatting in delivery activity when send fails.
        transport.nextOutcome = TransportSendOutcome.failed(
          'AnyhowException(connection timed out)\nStack backtrace:\n  0: foo',
        );
        await tester.ensureVisible(
          find.byKey(const Key('playlist-asset-send-photo-2')),
        );
        await tester.pumpAndSettle();
        await tester.tap(find.byKey(const Key('playlist-asset-send-photo-2')));
        for (var i = 0; i < 6 && transport.sent.length < 2; i++) {
          await tester.runAsync(
            () => Future<void>.delayed(const Duration(milliseconds: 20)),
          );
          await tester.pump();
        }
        await tester.pumpAndSettle();

        await tester.scrollUntilVisible(
          find.byKey(const Key('history-error-tag-living')),
          150,
        );
        final errText = tester.widget<Text>(
          find.byKey(const Key('history-error-tag-living')),
        );
        expect(errText.data, isNot(contains('AnyhowException')));
        expect(errText.data, isNot(contains('Stack backtrace')));
        expect(errText.data, contains('timed out'));
      },
    );

    test(
      'rebindDurableDataDir migrates pre-rebind photos and edits without loss '
      'to both empty and pre-populated durable directories',
      () async {
        final tempRoot = Directory.systemTemp.createTempSync('od_pl_temp_');
        final durableEmpty = Directory.systemTemp.createTempSync('od_pl_dur1_');
        final durableExisting = Directory.systemTemp.createTempSync(
          'od_pl_dur2_',
        );
        addTearDown(() {
          for (final d in [tempRoot, durableEmpty, durableExisting]) {
            if (d.existsSync()) d.deleteSync(recursive: true);
          }
        });

        final driver = _FakeIntakeDriver();
        addTearDown(driver.dispose);
        final intake = ImageIntakeController(driver: driver);
        addTearDown(intake.dispose);
        final ble = BleBridgeController(
          driver: UniversalBlePlatformDriver(),
          simulated: true,
        );
        addTearDown(ble.dispose);

        // Case A: Rebind from tempRoot -> empty durable directory after user
        // already picked a photo and changed cadence before rebind finished.
        final hostA = StudioPlaylistHost(
          platformConfig: StudioPlatformConfig.forPlatform(
            StudioRuntimePlatform.linux,
            playlistStatePath: '${tempRoot.path}/playlist_schedule_v1.json',
          ),
          ble: ble,
          intake: intake,
          useInMemoryStoresOverride: false,
        );
        addTearDown(hostA.dispose);
        final runtimeA = hostA.ensureRuntime();
        driver.nextBatch = ImageIntakeBatch(
          source: ImageIntakeSource.localPicker,
          retention: ImageRetentionMode.playlist,
          items: [
            IntakeItem(
              id: 'pre-rebind-photo',
              orderIndex: 0,
              source: ImageIntakeSource.localPicker,
              retention: ImageRetentionMode.playlist,
              mimeType: 'image/png',
              cachedPath: null,
              byteLength: _valid1x1Png.length,
              inlineBytes: _valid1x1Png,
              errorCode: null,
              errorMessage: null,
            ),
          ],
        );
        expect(await hostA.pickAndAddPhotos(), 1);
        final preId = runtimeA.scheduler
            .playlistOf(StudioPlaylistHost.defaultPlaylistId)!
            .assetIds
            .single;
        runtimeA.updatePlaylist(
          runtimeA.scheduler
              .playlistOf(StudioPlaylistHost.defaultPlaylistId)!
              .copyWith(interval: const Duration(hours: 1)),
        );

        await hostA.rebindDurableDataDirForTest(durableEmpty.path);
        hostA.dispose();

        // Cold restart directly on durableEmpty -> photo blob + 1h interval intact!
        final hostARestart = StudioPlaylistHost(
          platformConfig: StudioPlatformConfig.forPlatform(
            StudioRuntimePlatform.linux,
            playlistStatePath: '${durableEmpty.path}/playlist_schedule_v1.json',
          ),
          ble: ble,
          intake: intake,
          useInMemoryStoresOverride: false,
        );
        addTearDown(hostARestart.dispose);
        final rtARestart = hostARestart.ensureRuntime();
        final restoredA = rtARestart.scheduler.playlistOf(
          StudioPlaylistHost.defaultPlaylistId,
        )!;
        expect(restoredA.assetIds, [preId]);
        expect(restoredA.interval, const Duration(hours: 1));
        final loadedA = await rtARestart.scheduler.assetStore.loadAsset(preId);
        expect(loadedA.isAvailable, isTrue);
        expect(loadedA.bytes, _valid1x1Png);

        // Case B: Rebind into a durable directory that ALREADY has a saved
        // playlist photo -> both durable AND pre-rebind photos are preserved!
        final seedHost = StudioPlaylistHost(
          platformConfig: StudioPlatformConfig.forPlatform(
            StudioRuntimePlatform.linux,
            playlistStatePath:
                '${durableExisting.path}/playlist_schedule_v1.json',
          ),
          ble: ble,
          intake: intake,
          useInMemoryStoresOverride: false,
        );
        final seedRt = seedHost.ensureRuntime();
        seedRt.scheduler.assetStore.retainBytes(
          assetId: 'existing-durable-photo',
          bytes: _valid1x1Png,
          playlistId: StudioPlaylistHost.defaultPlaylistId,
        );
        seedRt.updatePlaylist(
          seedRt.scheduler
              .playlistOf(StudioPlaylistHost.defaultPlaylistId)!
              .copyWith(assetIds: ['existing-durable-photo']),
        );
        seedHost.dispose();

        final tempRoot2 = Directory.systemTemp.createTempSync('od_pl_temp2_');
        addTearDown(() {
          if (tempRoot2.existsSync()) tempRoot2.deleteSync(recursive: true);
        });
        final hostB = StudioPlaylistHost(
          platformConfig: StudioPlatformConfig.forPlatform(
            StudioRuntimePlatform.linux,
            playlistStatePath: '${tempRoot2.path}/playlist_schedule_v1.json',
          ),
          ble: ble,
          intake: intake,
          useInMemoryStoresOverride: false,
        );
        addTearDown(hostB.dispose);
        final rtB = hostB.ensureRuntime();
        expect(await hostB.pickAndAddPhotos(), 1);
        final newTempId = rtB.scheduler
            .playlistOf(StudioPlaylistHost.defaultPlaylistId)!
            .assetIds
            .single;
        await hostB.rebindDurableDataDirForTest(durableExisting.path);

        final merged = rtB.scheduler.playlistOf(
          StudioPlaylistHost.defaultPlaylistId,
        )!;
        expect(merged.assetIds, ['existing-durable-photo', newTempId]);
        expect(
          (await rtB.scheduler.assetStore.loadAsset('existing-durable-photo'))
              .isAvailable,
          isTrue,
        );
        expect(
          (await rtB.scheduler.assetStore.loadAsset(newTempId)).isAvailable,
          isTrue,
        );
      },
    );

    test(
      'legacy v1 snapshot without playlists key restores cleanly, reconciles '
      'lanes, and live reloadFromStore cancels active in-flight attempts',
      () async {
        final legacyJson = '''
{
  "schemaVersion": 1,
  "nextSlotId": 4,
  "nextAttemptId": 9,
  "lanes": {
    "studio-default": {
      "laneId": "studio-default",
      "playlistId": "studio-default",
      "targetIds": ["tag-1"],
      "status": "paused",
      "orderedCursor": 99,
      "shuffleBag": ["stale-asset", "img-a"],
      "shuffleCycleCount": 1,
      "perTargetHistory": {}
    }
  }
}
''';
        final decoded = PlaylistSchedulerSnapshot.decodeJson(legacyJson);
        expect(decoded.playlists, isEmpty);
        expect(decoded.lanes.containsKey('studio-default'), isTrue);

        final tmpDir = Directory.systemTemp.createTempSync('od_pl_legacy_');
        addTearDown(() {
          if (tmpDir.existsSync()) tmpDir.deleteSync(recursive: true);
        });
        final stateFile = File('${tmpDir.path}/state.json')
          ..writeAsStringSync(legacyJson);

        final completer = Completer<TransportSendOutcome>();
        final cancelled = <int>[];
        final slowTransport = _HangingTransport(
          completer: completer,
          onCancel: cancelled.add,
        );
        final assets = InMemoryGalleryAssetStore()
          ..retainBytes(
            assetId: 'img-a',
            bytes: _valid1x1Png,
            playlistId: 'studio-default',
          );
        final gate = RustTargetLeaseAdmissionGate();
        addTearDown(gate.dispose);
        final clock = FakePlaylistClock(DateTime.utc(2026, 7, 1, 12, 0));

        final scheduler = PlaylistScheduler(
          clock: clock,
          assetStore: assets,
          transport: slowTransport,
          stateStore: FilePlaylistStateStore(filePath: stateFile.path),
          admissionGate: gate,
          targetProfiles: const {
            'tag-1': TargetDisplayProfile(
              targetId: 'tag-1',
              width: 400,
              height: 300,
              colorSchemeWire: 0,
            ),
          },
        );
        final runtime = PlaylistRuntime(
          scheduler: scheduler,
          clock: clock,
          capabilities: StudioPlatformConfig.forPlatform(
            StudioRuntimePlatform.linux,
          ),
        );
        addTearDown(runtime.dispose);

        runtime.registerPlaylist(
          const PlaylistDefinition(
            id: 'studio-default',
            name: 'Legacy Restored',
            assetIds: ['img-a'],
            targetIds: ['tag-1'],
            interval: Duration(minutes: 10),
            playbackMode: PlaylistPlaybackMode.ordered,
          ),
        );

        // Start an in-flight send that hangs, then trigger live reloadFromStore().
        final sendFuture = runtime.sendNow('studio-default', assetId: 'img-a');
        await Future<void>.delayed(Duration.zero);
        expect(gate.isTargetBusy('tag-1'), isTrue);

        // Write legacy snapshot back and reload live.
        stateFile.writeAsStringSync(legacyJson);
        runtime.reloadFromStore();

        // Active in-flight attempt must have been cancelled and its lease released!
        expect(cancelled, isNotEmpty);
        expect(gate.isTargetBusy('tag-1'), isFalse);

        // Restored lane cursor & shuffleBag must be reconciled against ['img-a'].
        final lane = scheduler.laneOf('studio-default')!;
        expect(lane.orderedCursor, 0);
        expect(lane.shuffleBag, ['img-a']);

        // Late completion from cancelled attempt is cleanly ignored.
        completer.complete(TransportSendOutcome.refreshCompleted);
        await sendFuture;
      },
    );

    test('pickAndAddPhotos returns 0 when ImageIntakeController is busy with a '
        'concurrent Studio single-pick (never ingests Studio pick into playlist)', () async {
      final gateCompleter = Completer<ImageIntakeBatch?>();
      final busyDriver = _ControllableIntakeDriver(
        onPick: ({required allowMultiple}) => gateCompleter.future,
      );
      addTearDown(busyDriver.dispose);
      final intake = ImageIntakeController(driver: busyDriver);
      addTearDown(intake.dispose);
      final ble = BleBridgeController(
        driver: UniversalBlePlatformDriver(),
        simulated: true,
      );
      addTearDown(ble.dispose);
      final host = StudioPlaylistHost(
        platformConfig: StudioPlatformConfig.portable(),
        ble: ble,
        intake: intake,
        useInMemoryStoresOverride: true,
      );
      addTearDown(host.dispose);
      final runtime = host.ensureRuntime();

      // Start a Studio single-pick that is still open.
      final studioPickFuture = intake.pickSingle();
      await Future<void>.delayed(Duration.zero);

      // While Studio picker is busy, call pickAndAddPhotos() -> must return 0.
      final playlistPickFuture = host.pickAndAddPhotos();

      // Now Studio single-pick finishes with a photo.
      gateCompleter.complete(
        ImageIntakeBatch(
          source: ImageIntakeSource.localPicker,
          retention: ImageRetentionMode.transient,
          items: [
            IntakeItem(
              id: 'studio-only-photo',
              orderIndex: 0,
              source: ImageIntakeSource.localPicker,
              retention: ImageRetentionMode.transient,
              mimeType: 'image/png',
              cachedPath: null,
              byteLength: _valid1x1Png.length,
              inlineBytes: _valid1x1Png,
              errorCode: null,
              errorMessage: null,
            ),
          ],
        ),
      );

      expect(await playlistPickFuture, 0);
      await studioPickFuture;
      expect(
        runtime.scheduler
            .playlistOf(StudioPlaylistHost.defaultPlaylistId)!
            .assetIds,
        isEmpty,
      );
    });

    test('FE-1: pickAndAddPhotos preserves concurrent playlist edits/reorders '
        'that happen while intake bytes are being read', () async {
      final tmpDir = Directory.systemTemp.createTempSync('od_pl_race_');
      addTearDown(() {
        if (tmpDir.existsSync()) tmpDir.deleteSync(recursive: true);
      });
      final photoFile = File('${tmpDir.path}/picked.png')
        ..writeAsBytesSync(_valid1x1Png);

      final pickGate = Completer<ImageIntakeBatch?>();
      final driver = _ControllableIntakeDriver(
        onPick: ({required allowMultiple}) => pickGate.future,
      );
      addTearDown(driver.dispose);
      final intake = ImageIntakeController(driver: driver);
      addTearDown(intake.dispose);
      final ble = BleBridgeController(
        driver: UniversalBlePlatformDriver(),
        simulated: true,
      );
      addTearDown(ble.dispose);

      final host = StudioPlaylistHost(
        platformConfig: StudioPlatformConfig.portable(),
        ble: ble,
        intake: intake,
        useInMemoryStoresOverride: true,
      );
      addTearDown(host.dispose);
      final runtime = host.ensureRuntime();
      runtime.scheduler.assetStore.retainBytes(
        assetId: 'a1',
        bytes: _valid1x1Png,
        playlistId: StudioPlaylistHost.defaultPlaylistId,
      );
      runtime.scheduler.assetStore.retainBytes(
        assetId: 'a2',
        bytes: _valid1x1Png,
        playlistId: StudioPlaylistHost.defaultPlaylistId,
      );
      runtime.updatePlaylist(
        runtime.scheduler
            .playlistOf(StudioPlaylistHost.defaultPlaylistId)!
            .copyWith(assetIds: const ['a1', 'a2']),
      );

      // Start pickAndAddPhotos while user concurrently reorders & changes interval.
      final pickFuture = host.pickAndAddPhotos();
      await Future<void>.delayed(Duration.zero);

      runtime.reorderAsset(StudioPlaylistHost.defaultPlaylistId, 0, 1);
      runtime.updatePlaylist(
        runtime.scheduler
            .playlistOf(StudioPlaylistHost.defaultPlaylistId)!
            .copyWith(interval: const Duration(hours: 6)),
      );

      pickGate.complete(
        ImageIntakeBatch(
          source: ImageIntakeSource.localPicker,
          retention: ImageRetentionMode.playlist,
          items: [
            IntakeItem(
              id: 'new-picked',
              orderIndex: 0,
              source: ImageIntakeSource.localPicker,
              retention: ImageRetentionMode.playlist,
              mimeType: 'image/png',
              cachedPath: photoFile.path,
              byteLength: _valid1x1Png.length,
              inlineBytes: null,
              errorCode: null,
              errorMessage: null,
            ),
          ],
        ),
      );

      expect(await pickFuture, 1);
      final finalPl = runtime.scheduler.playlistOf(
        StudioPlaylistHost.defaultPlaylistId,
      )!;
      expect(finalPl.interval, const Duration(hours: 6));
      expect(finalPl.assetIds.take(2), equals(const ['a2', 'a1']));
      expect(finalPl.assetIds.length, 3);
    });

    test(
      'FE-1: rebindDurableDataDir preserves pre-rebind edits across multiple '
      'playlists (not only defaultPlaylistId)',
      () async {
        final tempRoot = Directory.systemTemp.createTempSync('od_pl_multi1_');
        final durableRoot = Directory.systemTemp.createTempSync(
          'od_pl_multi2_',
        );
        addTearDown(() {
          for (final d in [tempRoot, durableRoot]) {
            if (d.existsSync()) d.deleteSync(recursive: true);
          }
        });

        final driver = _FakeIntakeDriver();
        addTearDown(driver.dispose);
        final intake = ImageIntakeController(driver: driver);
        addTearDown(intake.dispose);
        final ble = BleBridgeController(
          driver: UniversalBlePlatformDriver(),
          simulated: true,
        );
        addTearDown(ble.dispose);

        // Seed durable directory with an existing default playlist.
        final seed = StudioPlaylistHost(
          platformConfig: StudioPlatformConfig.forPlatform(
            StudioRuntimePlatform.linux,
            playlistStatePath: '${durableRoot.path}/playlist_schedule_v1.json',
          ),
          ble: ble,
          intake: intake,
          useInMemoryStoresOverride: false,
        );
        final seedRt = seed.ensureRuntime();
        seedRt.scheduler.assetStore.retainBytes(
          assetId: 'durable_a',
          bytes: _valid1x1Png,
          playlistId: StudioPlaylistHost.defaultPlaylistId,
        );
        seedRt.updatePlaylist(
          seedRt.scheduler
              .playlistOf(StudioPlaylistHost.defaultPlaylistId)!
              .copyWith(assetIds: const ['durable_a']),
        );
        seed.dispose();

        // Boot on tempRoot, create a secondary custom playlist, then rebind.
        final host = StudioPlaylistHost(
          platformConfig: StudioPlatformConfig.forPlatform(
            StudioRuntimePlatform.linux,
            playlistStatePath: '${tempRoot.path}/playlist_schedule_v1.json',
          ),
          ble: ble,
          intake: intake,
          useInMemoryStoresOverride: false,
        );
        addTearDown(host.dispose);
        final rt = host.ensureRuntime();
        rt.scheduler.assetStore.retainBytes(
          assetId: 'custom_b',
          bytes: _valid1x1Png,
          playlistId: 'desk-frame',
        );
        rt.registerPlaylist(
          const PlaylistDefinition(
            id: 'desk-frame',
            name: 'Desk Frame',
            assetIds: ['custom_b'],
            targetIds: [],
            interval: Duration(minutes: 30),
            playbackMode: PlaylistPlaybackMode.ordered,
          ),
        );

        await host.rebindDurableDataDirForTest(durableRoot.path);
        expect(
          rt.scheduler
              .playlistOf(StudioPlaylistHost.defaultPlaylistId)!
              .assetIds,
          equals(const ['durable_a']),
        );
        final custom = rt.scheduler.playlistOf('desk-frame');
        expect(custom, isNotNull);
        expect(custom!.assetIds, equals(const ['custom_b']));
        expect(
          (await rt.scheduler.assetStore.loadAsset('custom_b')).isAvailable,
          isTrue,
        );
      },
    );
  });
}

class _HangingTransport implements PlaylistTransport {
  _HangingTransport({required this.completer, required this.onCancel});

  final Completer<TransportSendOutcome> completer;
  final void Function(int attemptId) onCancel;

  @override
  Future<TransportSendOutcome> send(PlaylistSendRequest request) =>
      completer.future;

  @override
  void cancel(int attemptId) => onCancel(attemptId);
}

class _ControllableIntakeDriver implements ImageIntakeDriver {
  _ControllableIntakeDriver({required this.onPick});

  final Future<ImageIntakeBatch?> Function({required bool allowMultiple})
  onPick;
  final _shareController = StreamController<ImageIntakeBatch>.broadcast();

  @override
  Stream<ImageIntakeBatch> get incomingShareStream => _shareController.stream;

  @override
  Future<ImageIntakeBatch?> getInitialSharedBatch() async => null;

  @override
  Future<ImageIntakeBatch?> pickVisualMedia({
    required bool allowMultiple,
    int maxItems = 10,
    ImageRetentionMode retention = ImageRetentionMode.transient,
  }) => onPick(allowMultiple: allowMultiple);

  @override
  Future<Uint8List> readItemBytes(IntakeItem item) async =>
      item.inlineBytes ?? Uint8List(0);

  @override
  Future<void> clearTransientIntakeCache() async {}

  void dispose() {
    _shareController.close();
  }
}
