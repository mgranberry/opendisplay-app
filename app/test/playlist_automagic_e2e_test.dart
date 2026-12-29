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
        expect(find.byKey(const Key('playlist-guidance-banner')), findsOneWidget);
        expect(find.text('Living Room Frame (800×480)'), findsOneWidget);
        expect(find.text('Desk X4 (480×800)'), findsOneWidget);

        // Toggle Living Room Frame ON via UI chip.
        await tester.tap(find.byKey(const Key('playlist-target-chip-tag-living')));
        await tester.pumpAndSettle();
        expect(
          scheduler.playlistOf('studio-default')!.targetIds,
          ['tag-living'],
        );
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
        expect(
          scheduler.playlistOf('studio-default')!.assetIds,
          ['photo-2', 'photo-1'],
        );

        // Remove photo-1 -> deleted from playlist and FileGalleryAssetStore!
        await tester.ensureVisible(
          find.byKey(const Key('playlist-asset-remove-photo-1')),
        );
        await tester.pumpAndSettle();
        await tester.tap(find.byKey(const Key('playlist-asset-remove-photo-1')));
        await tester.pumpAndSettle();
        expect(
          scheduler.playlistOf('studio-default')!.assetIds,
          ['photo-2'],
        );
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
  });
}
