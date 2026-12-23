import 'dart:async';
import 'dart:math';
import 'dart:typed_data';

import 'package:flutter_test/flutter_test.dart';
import 'package:opendisplay_studio/src/gallery/gallery.dart';

import 'support/rust_mirror_store_test_helper.dart';

RustTargetLeaseAdmissionGate _newAdmissionGate() {
  final gate = RustTargetLeaseAdmissionGate();
  addTearDown(gate.dispose);
  return gate;
}

class _ScriptedTransport implements PlaylistTransport {
  _ScriptedTransport({
    Future<TransportSendOutcome> Function(PlaylistSendRequest req)? onSend,
  }) : _onSend = onSend; // ignore: prefer_initializing_formals

  Future<TransportSendOutcome> Function(PlaylistSendRequest req)? _onSend;
  final List<PlaylistSendRequest> sentRequests = [];
  final List<int> cancelledAttemptIds = [];

  void setHandler(
    Future<TransportSendOutcome> Function(PlaylistSendRequest req) handler,
  ) {
    _onSend = handler;
  }

  @override
  Future<TransportSendOutcome> send(PlaylistSendRequest request) async {
    sentRequests.add(request);
    final handler = _onSend;
    if (handler != null) {
      return handler(request);
    }
    return TransportSendOutcome.refreshCompleted;
  }

  @override
  void cancel(int attemptId) {
    cancelledAttemptIds.add(attemptId);
  }
}

Uint8List _bytesFor(String label) => Uint8List.fromList(label.codeUnits);

const _monoProfile = TargetDisplayProfile(
  targetId: 't1',
  width: 400,
  height: 300,
  colorSchemeWire: 0,
  supportsColor: false,
  supportsPartialRefresh: false,
  supportedAlgorithms: {'burkes', 'atkinson', 'floyd_steinberg'},
  defaultSettings: ImageRenderDefaults(
    fitMode: 'cover',
    rotationDeg: 0,
    crop: CropRect.full,
    algorithm: 'burkes',
    autoContrast: true,
    contrast: 1.0,
    exposure: 1.0,
    saturation: 1.0,
    toneMapKnee: 0.0,
    refreshMode: 'full',
  ),
);

const _colorProfile = TargetDisplayProfile(
  targetId: 't2',
  width: 800,
  height: 480,
  colorSchemeWire: 5,
  supportsColor: true,
  supportsPartialRefresh: true,
  supportedAlgorithms: {'burkes', 'atkinson', 'floyd_steinberg', 'dizzy'},
  defaultSettings: ImageRenderDefaults(
    fitMode: 'contain',
    rotationDeg: 0,
    crop: CropRect.full,
    algorithm: 'dizzy',
    autoContrast: true,
    contrast: 1.0,
    exposure: 1.0,
    saturation: 1.0,
    toneMapKnee: 0.0,
    refreshMode: 'full',
  ),
);

const _thirdProfile = TargetDisplayProfile(
  targetId: 't3',
  width: 600,
  height: 448,
  colorSchemeWire: 5,
  supportsColor: true,
  supportsPartialRefresh: true,
);

InMemoryGalleryAssetStore _seedThreeAssets({String playlistId = 'p1'}) {
  final store = InMemoryGalleryAssetStore();
  store.retainBytes(assetId: 'img-a', bytes: _bytesFor('A'), playlistId: playlistId);
  store.retainBytes(assetId: 'img-b', bytes: _bytesFor('B'), playlistId: playlistId);
  store.retainBytes(assetId: 'img-c', bytes: _bytesFor('C'), playlistId: playlistId);
  return store;
}

void main() {
  setUpAll(() async {
    await ensureTestRustLib();
  });

  final t0 = DateTime.utc(2026, 5, 1, 10, 0, 0);

  group('OD-52: 3 images + 2 targets playback & group fan-out', () {
    test('ordered cycling fans out one shared choice per group slot', () async {
      final clock = FakePlaylistClock(t0);
      final assetStore = _seedThreeAssets();
      final transport = _ScriptedTransport();
      final stateStore = InMemoryPlaylistStateStore();
      final gate = _newAdmissionGate();

      final scheduler = PlaylistScheduler(
        clock: clock,
        assetStore: assetStore,
        transport: transport,
        stateStore: stateStore,
        admissionGate: gate,
        targetProfiles: {'t1': _monoProfile, 't2': _colorProfile},
      );

      scheduler.registerPlaylist(
        const PlaylistDefinition(
          id: 'p1',
          name: 'Living Room Group',
          assetIds: ['img-a', 'img-b', 'img-c'],
          targetIds: ['t1', 't2'],
          scheduleScope: PlaylistScheduleScope.group,
          interval: Duration(minutes: 10),
          playbackMode: PlaylistPlaybackMode.ordered,
        ),
      );

      await scheduler.play('p1', triggerImmediately: true);

      final expectedOrder = ['img-a', 'img-b', 'img-c', 'img-a', 'img-b'];
      for (var i = 0; i < expectedOrder.length; i++) {
        if (i > 0) {
          clock.advance(const Duration(minutes: 10));
          await scheduler.tick();
        }
        final lane = scheduler.laneOf('p1')!;
        final expectedAsset = expectedOrder[i];
        expect(lane.selectedAssetId, expectedAsset);
        expect(lane.activeSlot!.assetId, expectedAsset);
        expect(lane.activeSlot!.allCompleted, isTrue);

        expect(lane.historyFor('t1').lastAttemptedAssetId, expectedAsset);
        expect(lane.historyFor('t1').lastCompletedAssetId, expectedAsset);
        expect(lane.historyFor('t2').lastAttemptedAssetId, expectedAsset);
        expect(lane.historyFor('t2').lastCompletedAssetId, expectedAsset);
      }

      // 5 slots * 2 targets = 10 sends, each pair sharing the exact same assetId.
      expect(transport.sentRequests.length, 10);
      for (var slot = 0; slot < 5; slot++) {
        final s1 = transport.sentRequests[slot * 2];
        final s2 = transport.sentRequests[slot * 2 + 1];
        expect(s1.slotId, s2.slotId);
        expect(s1.assetId, expectedOrder[slot]);
        expect(s2.assetId, expectedOrder[slot]);
      }
      expect(gate.isTargetBusy('t1'), isFalse);
      expect(gate.isTargetBusy('t2'), isFalse);
    });

    test(
      'default shuffle covers all 3 images per cycle without repeats',
      () async {
        final clock = FakePlaylistClock(t0);
        final assetStore = _seedThreeAssets();
        final transport = _ScriptedTransport();
        final stateStore = InMemoryPlaylistStateStore();
        final gate = _newAdmissionGate();

        const playlist = PlaylistDefinition(
          id: 'p1',
          assetIds: ['img-a', 'img-b', 'img-c'],
          targetIds: ['t1', 't2'],
          interval: Duration(minutes: 10),
        );
        // Default playback mode MUST be shuffle.
        expect(playlist.playbackMode, PlaylistPlaybackMode.shuffle);
        expect(playlist.sendNowResetsSchedule, isFalse);

        final scheduler = PlaylistScheduler(
          clock: clock,
          assetStore: assetStore,
          transport: transport,
          stateStore: stateStore,
          admissionGate: gate,
          targetProfiles: {'t1': _monoProfile, 't2': _colorProfile},
          random: Random(42),
        );
        scheduler.registerPlaylist(playlist);

        final cycle1 = <String>[];
        final cycle2 = <String>[];

        await scheduler.play('p1', triggerImmediately: true);
        cycle1.add(scheduler.laneOf('p1')!.selectedAssetId!);

        for (var i = 1; i < 6; i++) {
          clock.advance(const Duration(minutes: 10));
          await scheduler.tick();
          final picked = scheduler.laneOf('p1')!.selectedAssetId!;
          if (i < 3) {
            cycle1.add(picked);
          } else {
            cycle2.add(picked);
          }
          // Group slot sends identical asset to both targets.
          final lane = scheduler.laneOf('p1')!;
          expect(lane.historyFor('t1').lastCompletedAssetId, picked);
          expect(lane.historyFor('t2').lastCompletedAssetId, picked);
        }

        expect(cycle1.toSet(), {'img-a', 'img-b', 'img-c'});
        expect(cycle2.toSet(), {'img-a', 'img-b', 'img-c'});
        expect(scheduler.laneOf('p1')!.shuffleCycleCount, 2);
      },
    );

    test(
      'persists choice BEFORE fan-out and resumes mid-fan-out restart without re-drawing',
      () async {
        final clock = FakePlaylistClock(t0);
        final assetStore = _seedThreeAssets();
        final stateStore = InMemoryPlaylistStateStore();
        final gate = _newAdmissionGate();
        final t2Hang = Completer<TransportSendOutcome>();
        String? persistedBeforeFirstSend;

        final transport1 = _ScriptedTransport(
          onSend: (req) async {
            if (req.targetProfile.targetId == 't1') {
              // Choice MUST already be persisted in JSON store before fan-out completes.
              persistedBeforeFirstSend = stateStore.load()?.lanes['p1']?.activeSlot?.assetId;
              return TransportSendOutcome.refreshCompleted;
            }
            // Simulate process crash while T2 is still in flight.
            return t2Hang.future;
          },
        );

        const playlist = PlaylistDefinition(
          id: 'p1',
          assetIds: ['img-a', 'img-b', 'img-c'],
          targetIds: ['t1', 't2'],
          interval: Duration(minutes: 10),
          playbackMode: PlaylistPlaybackMode.shuffle,
        );

        final scheduler1 = PlaylistScheduler(
          clock: clock,
          assetStore: assetStore,
          transport: transport1,
          stateStore: stateStore,
          admissionGate: gate,
          targetProfiles: {'t1': _monoProfile, 't2': _colorProfile},
          random: Random(7),
        );
        scheduler1.registerPlaylist(playlist);

        // Start slot 1; do not await t2Hang (simulating crash mid-fan-out).
        unawaited(scheduler1.play('p1', triggerImmediately: true));
        await Future<void>.delayed(Duration.zero);

        final chosenAsset = scheduler1.laneOf('p1')!.activeSlot!.assetId;
        expect(persistedBeforeFirstSend, chosenAsset);
        expect(
          scheduler1.laneOf('p1')!.historyFor('t1').lastCompletedAssetId,
          chosenAsset,
        );
        expect(
          scheduler1.laneOf('p1')!.historyFor('t2').lastCompletedAssetId,
          isNull,
        );

        // Restart into a brand-new scheduler & fresh admission gate from persisted JSON
        // (retiring the crashed process's leases in Rust TargetLeaseRegistry).
        gate.dispose();
        final transport2 = _ScriptedTransport();
        final gate2 = _newAdmissionGate();
        clock.advance(const Duration(minutes: 2)); // Still inside the 10-minute slot.

        final scheduler2 = PlaylistScheduler(
          clock: clock,
          assetStore: assetStore,
          transport: transport2,
          stateStore: stateStore,
          admissionGate: gate2,
          targetProfiles: {'t1': _monoProfile, 't2': _colorProfile},
          random: Random(999), // Different RNG seed would draw differently if re-drawn!
        );
        scheduler2.registerPlaylist(playlist);

        await scheduler2.tick();

        // Only T2 should be retried, and with the EXACT same persisted choice.
        expect(transport2.sentRequests.length, 1);
        expect(transport2.sentRequests.single.targetProfile.targetId, 't2');
        expect(transport2.sentRequests.single.assetId, chosenAsset);

        final resumedLane = scheduler2.laneOf('p1')!;
        expect(resumedLane.activeSlot!.allCompleted, isTrue);
        expect(resumedLane.historyFor('t1').lastCompletedAssetId, chosenAsset);
        expect(resumedLane.historyFor('t2').lastCompletedAssetId, chosenAsset);

        // Complete orphaned completer so no dangling future remains.
        t2Hang.complete(TransportSendOutcome.cancelled);
      },
    );

    test(
      'stable choice after offline retry and transport ACK alone does not complete refresh',
      () async {
        final clock = FakePlaylistClock(t0);
        final assetStore = _seedThreeAssets();
        final stateStore = InMemoryPlaylistStateStore();
        final gate = _newAdmissionGate();

        var t2Attempt = 0;
        final transport = _ScriptedTransport(
          onSend: (req) async {
            if (req.targetProfile.targetId == 't1') {
              return TransportSendOutcome.refreshCompleted;
            }
            t2Attempt++;
            if (t2Attempt == 1) {
              return TransportSendOutcome.offline('BLE link unreachable');
            }
            if (t2Attempt == 2) {
              // Transport ACK alone MUST NOT mark refresh completed.
              return TransportSendOutcome.transportAckOnly;
            }
            return TransportSendOutcome.refreshCompleted;
          },
        );

        final scheduler = PlaylistScheduler(
          clock: clock,
          assetStore: assetStore,
          transport: transport,
          stateStore: stateStore,
          admissionGate: gate,
          targetProfiles: {'t1': _monoProfile, 't2': _colorProfile},
          random: Random(123),
        );
        scheduler.registerPlaylist(
          const PlaylistDefinition(
            id: 'p1',
            assetIds: ['img-a', 'img-b', 'img-c'],
            targetIds: ['t1', 't2'],
            interval: Duration(minutes: 10),
            playbackMode: PlaylistPlaybackMode.shuffle,
          ),
        );

        await scheduler.play('p1', triggerImmediately: true);
        final chosen = scheduler.laneOf('p1')!.activeSlot!.assetId;

        // After attempt 1: T1 completed, T2 offline (attempted != completed).
        var lane = scheduler.laneOf('p1')!;
        expect(lane.historyFor('t1').lastCompletedAssetId, chosen);
        expect(lane.historyFor('t2').lastAttemptedAssetId, chosen);
        expect(lane.historyFor('t2').lastCompletedAssetId, isNull);
        expect(
          lane.activeSlot!.targetStates['t2']!.phase,
          SlotTargetPhase.retryableFailure,
        );

        // Retry within slot -> transportAckOnly.
        clock.advance(const Duration(minutes: 2));
        await scheduler.tick();
        lane = scheduler.laneOf('p1')!;
        expect(lane.activeSlot!.assetId, chosen);
        expect(lane.historyFor('t2').lastAttemptedAssetId, chosen);
        expect(lane.historyFor('t2').lastCompletedAssetId, isNull);
        expect(
          scheduler.events.whereType<TargetAckWithoutRefreshEvent>().length,
          1,
        );

        // Retry again within slot -> refreshCompleted with exact same choice.
        clock.advance(const Duration(minutes: 2));
        await scheduler.tick();
        lane = scheduler.laneOf('p1')!;
        expect(lane.activeSlot!.assetId, chosen);
        expect(lane.historyFor('t2').lastCompletedAssetId, chosen);
        expect(lane.activeSlot!.allCompleted, isTrue);

        // T1 was sent once; T2 was sent 3 times, always with `chosen`.
        final t1Sends = transport.sentRequests
            .where((r) => r.targetProfile.targetId == 't1')
            .toList();
        final t2Sends = transport.sentRequests
            .where((r) => r.targetProfile.targetId == 't2')
            .toList();
        expect(t1Sends.length, 1);
        expect(t2Sends.length, 3);
        expect(t2Sends.every((r) => r.assetId == chosen), isTrue);
      },
    );

    test('independent per-tag schedules own independent positions and timing', () async {
      final clock = FakePlaylistClock(t0);
      final assetStore = _seedThreeAssets();
      final transport = _ScriptedTransport();
      final stateStore = InMemoryPlaylistStateStore();
      final gate = _newAdmissionGate();

      final scheduler = PlaylistScheduler(
        clock: clock,
        assetStore: assetStore,
        transport: transport,
        stateStore: stateStore,
        admissionGate: gate,
        targetProfiles: {'t1': _monoProfile, 't2': _colorProfile},
      );

      scheduler.registerPlaylist(
        const PlaylistDefinition(
          id: 'indep',
          assetIds: ['img-a', 'img-b', 'img-c'],
          targetIds: ['t1', 't2'],
          scheduleScope: PlaylistScheduleScope.independentPerTag,
          interval: Duration(minutes: 10),
          perTargetIntervals: {
            't1': Duration(minutes: 10),
            't2': Duration(minutes: 15),
          },
          playbackMode: PlaylistPlaybackMode.ordered,
        ),
      );

      await scheduler.play('indep', triggerImmediately: true);

      final t1LaneId = PlaylistScheduler.targetLaneId('indep', 't1');
      final t2LaneId = PlaylistScheduler.targetLaneId('indep', 't2');
      expect(scheduler.laneOf(t1LaneId)!.selectedAssetId, 'img-a');
      expect(scheduler.laneOf(t2LaneId)!.selectedAssetId, 'img-a');

      // t = +10m: only T1 advances to img-b; T2 stays on img-a.
      clock.advance(const Duration(minutes: 10));
      await scheduler.tick();
      expect(scheduler.laneOf(t1LaneId)!.selectedAssetId, 'img-b');
      expect(scheduler.laneOf(t2LaneId)!.selectedAssetId, 'img-a');

      // t = +15m: only T2 advances to img-b; T1 stays on img-b.
      clock.advance(const Duration(minutes: 5));
      await scheduler.tick();
      expect(scheduler.laneOf(t1LaneId)!.selectedAssetId, 'img-b');
      expect(scheduler.laneOf(t2LaneId)!.selectedAssetId, 'img-b');

      // Pause T1 only; t = +30m: T1 stays on img-b, T2 advances to img-c.
      scheduler.pause('indep', targetId: 't1');
      clock.advance(const Duration(minutes: 15));
      await scheduler.tick();
      expect(scheduler.laneOf(t1LaneId)!.selectedAssetId, 'img-b');
      expect(scheduler.laneOf(t2LaneId)!.selectedAssetId, 'img-c');
    });
  });

  group(
    'OD-52 + OD-150: per-image overrides, group edits, missing/expired assets, offline target & simultaneous manual send',
    () {
      test(
        'OD-150 asset retention, revoke isolation, and cross-playlist reference release',
        () async {
          final store = InMemoryGalleryAssetStore();
          store.retainBytes(assetId: 'img-a', bytes: _bytesFor('A'), playlistId: 'p1');
          store.retainBytes(assetId: 'img-b', bytes: _bytesFor('B'), playlistId: 'p1');
          store.retainBytes(assetId: 'img-c', bytes: _bytesFor('C'), playlistId: 'p1');
          store.addReference(assetId: 'img-a', playlistId: 'p2');

          // Revoke img-b -> img-a and img-c remain usable.
          store.markUnavailable(
            'img-b',
            availability: AssetAvailability.revoked,
            reason: 'User revoked picker URI permission',
          );
          expect((await store.loadAsset('img-a')).isAvailable, isTrue);
          expect((await store.loadAsset('img-b')).availability, AssetAvailability.revoked);
          expect((await store.loadAsset('img-c')).isAvailable, isTrue);

          // Release img-a from p1 -> still referenced by p2, so bytes stay intact.
          expect(store.releaseReference(assetId: 'img-a', playlistId: 'p1'), isFalse);
          expect((await store.loadAsset('img-a')).isAvailable, isTrue);

          // Release img-c from p1 (unreferenced) -> purged.
          expect(store.releaseReference(assetId: 'img-c', playlistId: 'p1'), isTrue);
          expect((await store.loadAsset('img-c')).availability, AssetAvailability.missing);
        },
      );

      test(
        'per-image overrides with explicit false, group edits, crop reset, and two panel profiles with unsupported settings',
        () async {
          final clock = FakePlaylistClock(t0);
          final assetStore = _seedThreeAssets();
          final transport = _ScriptedTransport();
          final stateStore = InMemoryPlaylistStateStore();
          final gate = _newAdmissionGate();

          final scheduler = PlaylistScheduler(
            clock: clock,
            assetStore: assetStore,
            transport: transport,
            stateStore: stateStore,
            admissionGate: gate,
            targetProfiles: {'t1': _monoProfile, 't2': _colorProfile},
          );

          const customCrop = CropRect(left: 0.1, top: 0.2, width: 0.5, height: 0.5);
          var playlist = const PlaylistDefinition(
            id: 'p1',
            assetIds: ['img-a', 'img-b', 'img-c'],
            targetIds: ['t1', 't2'],
            interval: Duration(minutes: 10),
            playbackMode: PlaylistPlaybackMode.ordered,
            groupSettings: ImageRenderOverrides(
              algorithm: 'burkes',
              saturation: 1.4,
              refreshMode: 'partial',
            ),
            imageOverrides: {
              'img-b': ImageRenderOverrides(
                crop: customCrop,
                autoContrast: false, // explicit false overrides display default true!
                contrast: 1.15,
              ),
            },
          );
          scheduler.registerPlaylist(playlist);

          // Preview resolver and upload payload must match identically.
          final previewMonoB = scheduler.resolveSettingsForTarget(
            playlistId: 'p1',
            assetId: 'img-b',
            targetId: 't1',
          );
          final previewColorB = scheduler.resolveSettingsForTarget(
            playlistId: 'p1',
            assetId: 'img-b',
            targetId: 't2',
          );

          expect(previewMonoB.crop, customCrop);
          expect(previewMonoB.autoContrast, isFalse);
          expect(previewMonoB.fieldSources['autoContrast'], SettingSource.imageOverride);
          expect(previewMonoB.contrast, 1.15);
          expect(previewMonoB.algorithm, 'burkes');
          // Monochrome panel reports saturation & partial refresh as unsupported.
          expect(previewMonoB.saturation, 1.0);
          expect(previewMonoB.refreshMode, 'full');
          expect(
            previewMonoB.unsupportedSettings.map((u) => u.field).toSet(),
            {'saturation', 'refreshMode'},
          );

          // Color panel supports both saturation & partial refresh.
          expect(previewColorB.saturation, 1.4);
          expect(previewColorB.refreshMode, 'partial');
          expect(previewColorB.unsupportedSettings, isEmpty);

          // Edit group dithering to 'dizzy' (unsupported on mono t1, supported on color t2)
          // and reset img-b's crop back to inherited.
          playlist = playlist.copyWith(
            groupSettings: playlist.groupSettings.copyWith(algorithm: 'dizzy'),
            imageOverrides: {
              'img-b': playlist.imageOverrides['img-b']!.copyWith(clearCrop: true),
            },
          );
          scheduler.updatePlaylist(playlist);

          await scheduler.sendNow('p1', assetId: 'img-b');

          final monoUpload = transport.sentRequests.firstWhere(
            (r) => r.targetProfile.targetId == 't1',
          );
          final colorUpload = transport.sentRequests.firstWhere(
            (r) => r.targetProfile.targetId == 't2',
          );

          // Upload resolved settings match preview resolver identically.
          expect(
            monoUpload.resolvedSettings,
            scheduler.resolveSettingsForTarget(
              playlistId: 'p1',
              assetId: 'img-b',
              targetId: 't1',
            ),
          );
          expect(
            colorUpload.resolvedSettings,
            scheduler.resolveSettingsForTarget(
              playlistId: 'p1',
              assetId: 'img-b',
              targetId: 't2',
            ),
          );

          // Crop was reset to inherited display default (CropRect.full).
          expect(monoUpload.resolvedSettings.crop, CropRect.full);
          expect(monoUpload.resolvedSettings.fieldSources['crop'], SettingSource.displayDefault);
          // Explicit autoContrast: false was preserved.
          expect(monoUpload.resolvedSettings.autoContrast, isFalse);
          // Group edit 'dizzy' applied to color t2, fell back with unsupported warning on mono t1.
          expect(colorUpload.resolvedSettings.algorithm, 'dizzy');
          expect(monoUpload.resolvedSettings.algorithm, 'burkes');
          expect(
            monoUpload.resolvedSettings.unsupportedSettings.map((u) => u.field).toSet(),
            {'algorithm', 'saturation', 'refreshMode'},
          );
        },
      );

      test(
        'missing/expired content, offline target, and simultaneous manual send do not block healthy queues',
        () async {
          final clock = FakePlaylistClock(t0);
          final assetStore = _seedThreeAssets(playlistId: 'p1');
          assetStore.retainBytes(
            assetId: 'healthy-d',
            bytes: _bytesFor('D'),
            playlistId: 'p2',
          );
          // Expire img-b in p1.
          assetStore.markUnavailable(
            'img-b',
            availability: AssetAvailability.expired,
            reason: 'Cloud picker grant expired',
          );

          final gate = _newAdmissionGate();
          final stateStore = InMemoryPlaylistStateStore();
          var t2Offline = true;

          final transport = _ScriptedTransport(
            onSend: (req) async {
              if (req.targetProfile.targetId == 't2' && t2Offline) {
                return TransportSendOutcome.offline('t2 sleeping');
              }
              return TransportSendOutcome.refreshCompleted;
            },
          );

          final scheduler = PlaylistScheduler(
            clock: clock,
            assetStore: assetStore,
            transport: transport,
            stateStore: stateStore,
            admissionGate: gate,
            targetProfiles: {
              't1': _monoProfile,
              't2': _colorProfile,
              't3': _thirdProfile,
            },
          );

          scheduler.registerPlaylist(
            const PlaylistDefinition(
              id: 'p1',
              assetIds: ['img-a', 'img-b', 'img-c'],
              targetIds: ['t1', 't2'],
              interval: Duration(minutes: 10),
              playbackMode: PlaylistPlaybackMode.ordered,
            ),
          );
          scheduler.registerPlaylist(
            const PlaylistDefinition(
              id: 'p2',
              assetIds: ['healthy-d'],
              targetIds: ['t3'],
              interval: Duration(minutes: 10),
              playbackMode: PlaylistPlaybackMode.ordered,
            ),
          );

          await scheduler.play('p1', triggerImmediately: true);
          await scheduler.play('p2', triggerImmediately: true);

          // Slot 1: img-a succeeded on t1, offline on t2; p2 succeeded healthy-d on t3.
          expect(scheduler.laneOf('p1')!.historyFor('t1').lastCompletedAssetId, 'img-a');
          expect(scheduler.laneOf('p1')!.historyFor('t2').lastAttemptedAssetId, 'img-a');
          expect(scheduler.laneOf('p1')!.historyFor('t2').lastCompletedAssetId, isNull);
          expect(scheduler.laneOf('p2')!.historyFor('t3').lastCompletedAssetId, 'healthy-d');

          // Simultaneous external manual send holds host admission lease on t1!
          final manualLease = gate
              .tryAcquire(
                targetId: 't1',
                jobId: 'external-manual-1',
                kind: HostJobKind.externalManualSend,
              )
              .lease!;
          t2Offline = false; // t2 comes back online.

          // Slot 2 fires: img-b is expired -> reported, skipped to img-c without blocking p2.
          // On p1: t1 is denied by host admission (simultaneous manual send), t2 completes img-c!
          clock.advance(const Duration(minutes: 10));
          await scheduler.tick();

          expect(
            scheduler.events.whereType<AssetUnavailableEvent>().any(
              (e) => e.assetId == 'img-b' && e.availability == AssetAvailability.expired,
            ),
            isTrue,
          );
          expect(
            scheduler.events.whereType<AdmissionDeniedEvent>().any(
              (e) => e.targetId == 't1',
            ),
            isTrue,
          );

          final p1Lane = scheduler.laneOf('p1')!;
          expect(p1Lane.activeSlot!.assetId, 'img-c');
          expect(p1Lane.historyFor('t1').lastCompletedAssetId, 'img-a'); // unchanged!
          expect(p1Lane.historyFor('t2').lastCompletedAssetId, 'img-c');
          expect(scheduler.laneOf('p2')!.historyFor('t3').lastCompletedAssetId, 'healthy-d');

          // Manual send finishes and releases t1; retry within slot delivers img-c to t1.
          manualLease.release();
          clock.advance(const Duration(minutes: 1));
          await scheduler.tick();

          expect(scheduler.laneOf('p1')!.historyFor('t1').lastAttemptedAssetId, 'img-c');
          expect(scheduler.laneOf('p1')!.historyFor('t1').lastCompletedAssetId, 'img-c');

          // Explicit Send now of expired img-b reports unavailability and keeps lastCompleted as img-c.
          final deadlineBefore = scheduler.laneOf('p1')!.nextDeadlineUtc;
          await scheduler.sendNow('p1', assetId: 'img-b');
          final afterExpiredSend = scheduler.laneOf('p1')!;
          expect(afterExpiredSend.nextDeadlineUtc, deadlineBefore);
          expect(afterExpiredSend.historyFor('t1').lastAttemptedAssetId, 'img-b');
          expect(afterExpiredSend.historyFor('t1').lastCompletedAssetId, 'img-c');
          expect(afterExpiredSend.historyFor('t1').lastError, isNotNull);
        },
      );

      test('Send now leaves next scheduled slot unchanged by default', () async {
        final clock = FakePlaylistClock(t0);
        final assetStore = _seedThreeAssets();
        final transport = _ScriptedTransport();
        final stateStore = InMemoryPlaylistStateStore();
        final gate = _newAdmissionGate();

        final scheduler = PlaylistScheduler(
          clock: clock,
          assetStore: assetStore,
          transport: transport,
          stateStore: stateStore,
          admissionGate: gate,
          targetProfiles: {'t1': _monoProfile},
        );
        scheduler.registerPlaylist(
          const PlaylistDefinition(
            id: 'p1',
            assetIds: ['img-a', 'img-b', 'img-c'],
            targetIds: ['t1'],
            interval: Duration(minutes: 10),
            playbackMode: PlaylistPlaybackMode.ordered,
          ),
        );

        await scheduler.play('p1', triggerImmediately: true);
        final anchor = scheduler.laneOf('p1')!.anchorUtc;
        final nextDeadline = scheduler.laneOf('p1')!.nextDeadlineUtc;
        expect(nextDeadline, t0.add(const Duration(minutes: 10)));

        // At +4m, trigger Send now for img-c -> deadline & anchor MUST NOT change.
        clock.advance(const Duration(minutes: 4));
        await scheduler.sendNow('p1', assetId: 'img-c');
        expect(scheduler.laneOf('p1')!.historyFor('t1').lastCompletedAssetId, 'img-c');
        expect(scheduler.laneOf('p1')!.anchorUtc, anchor);
        expect(scheduler.laneOf('p1')!.nextDeadlineUtc, nextDeadline);

        // At +10m (original deadline), scheduled slot fires right on time with img-b.
        clock.advance(const Duration(minutes: 6));
        await scheduler.tick();
        expect(scheduler.laneOf('p1')!.historyFor('t1').lastCompletedAssetId, 'img-b');
        expect(
          scheduler.laneOf('p1')!.nextDeadlineUtc,
          t0.add(const Duration(minutes: 20)),
        );
      });
    },
  );

  group(
    'OD-52: pause/cancel mid-send, missed slots, and backward/forward clock shifts',
    () {
      test(
        'pause and cancel during an active send reject stale completions',
        () async {
          final clock = FakePlaylistClock(t0);
          final assetStore = _seedThreeAssets();
          final stateStore = InMemoryPlaylistStateStore();
          final gate = _newAdmissionGate();

          final firstSendCompleter = Completer<TransportSendOutcome>();
          final secondSendCompleter = Completer<TransportSendOutcome>();
          var callNum = 0;

          final transport = _ScriptedTransport(
            onSend: (req) {
              callNum++;
              if (callNum == 1) return firstSendCompleter.future;
              if (callNum == 2) return secondSendCompleter.future;
              return Future.value(TransportSendOutcome.refreshCompleted);
            },
          );

          final scheduler = PlaylistScheduler(
            clock: clock,
            assetStore: assetStore,
            transport: transport,
            stateStore: stateStore,
            admissionGate: gate,
            targetProfiles: {'t1': _monoProfile},
          );
          scheduler.registerPlaylist(
            const PlaylistDefinition(
              id: 'p1',
              assetIds: ['img-a', 'img-b', 'img-c'],
              targetIds: ['t1'],
              interval: Duration(minutes: 10),
              playbackMode: PlaylistPlaybackMode.ordered,
            ),
          );

          // 1. Pause during active send -> cancels transport, releases lease, drops stale completion.
          final playFuture = scheduler.play('p1', triggerImmediately: true);
          await Future<void>.delayed(Duration.zero);
          expect(gate.isTargetBusy('t1'), isTrue);

          scheduler.pause('p1');
          expect(gate.isTargetBusy('t1'), isFalse);
          expect(transport.cancelledAttemptIds.length, 1);

          // Stale completion arrives late after pause.
          firstSendCompleter.complete(TransportSendOutcome.refreshCompleted);
          await playFuture;

          expect(scheduler.laneOf('p1')!.status, PlaylistRunState.paused);
          expect(scheduler.laneOf('p1')!.historyFor('t1').lastAttemptedAssetId, 'img-a');
          expect(scheduler.laneOf('p1')!.historyFor('t1').lastCompletedAssetId, isNull);
          expect(
            scheduler.events.whereType<StaleCompletionIgnoredEvent>().length,
            1,
          );

          // 2. Resume and trigger slot 2, then cancelActiveSend mid-flight.
          await scheduler.play('p1');
          clock.advance(const Duration(minutes: 10));
          final tickFuture = scheduler.tick();
          await Future<void>.delayed(Duration.zero);
          expect(gate.isTargetBusy('t1'), isTrue);

          final nextDeadlineBeforeCancel = scheduler.laneOf('p1')!.nextDeadlineUtc;
          scheduler.cancelActiveSend('p1');
          expect(gate.isTargetBusy('t1'), isFalse);
          expect(transport.cancelledAttemptIds.length, 2);

          // Late completion arrives after cancel -> MUST be dropped as stale.
          secondSendCompleter.complete(TransportSendOutcome.refreshCompleted);
          await tickFuture;

          expect(scheduler.laneOf('p1')!.status, PlaylistRunState.playing);
          expect(scheduler.laneOf('p1')!.nextDeadlineUtc, nextDeadlineBeforeCancel);
          expect(scheduler.laneOf('p1')!.historyFor('t1').lastCompletedAssetId, isNull);
          expect(
            scheduler.events.whereType<StaleCompletionIgnoredEvent>().length,
            2,
          );

          // Next scheduled slot fires cleanly on time and completes img-c.
          clock.advance(const Duration(minutes: 10));
          await scheduler.tick();
          expect(scheduler.laneOf('p1')!.historyFor('t1').lastCompletedAssetId, 'img-c');
        },
      );

      test(
        'restart after missed slots skips missed intervals with zero catch-up burst or double advancement',
        () async {
          final clock = FakePlaylistClock(t0);
          final assetStore = _seedThreeAssets();
          final stateStore = InMemoryPlaylistStateStore();
          final gate = _newAdmissionGate();
          final transport1 = _ScriptedTransport();

          const playlist = PlaylistDefinition(
            id: 'p1',
            assetIds: ['img-a', 'img-b', 'img-c'],
            targetIds: ['t1'],
            interval: Duration(minutes: 10),
            playbackMode: PlaylistPlaybackMode.ordered,
          );

          final scheduler1 = PlaylistScheduler(
            clock: clock,
            assetStore: assetStore,
            transport: transport1,
            stateStore: stateStore,
            admissionGate: gate,
            targetProfiles: {'t1': _monoProfile},
          );
          scheduler1.registerPlaylist(playlist);
          await scheduler1.play('p1', triggerImmediately: true);
          expect(scheduler1.laneOf('p1')!.historyFor('t1').lastCompletedAssetId, 'img-a');
          expect(scheduler1.laneOf('p1')!.nextDeadlineUtc, t0.add(const Duration(minutes: 10)));

          // App stops and restarts 55 minutes later (missing 10:10, 10:20, 10:30, 10:40 -> 4 missed slots, now in 10:50..11:00).
          clock.advance(const Duration(minutes: 55));

          final transport2 = _ScriptedTransport();
          final scheduler2 = PlaylistScheduler(
            clock: clock,
            assetStore: assetStore,
            transport: transport2,
            stateStore: stateStore,
            admissionGate: _newAdmissionGate(),
            targetProfiles: {'t1': _monoProfile},
          );
          scheduler2.registerPlaylist(playlist);

          await scheduler2.tick();

          // Exactly ONE send (no catch-up burst) and cursor advanced ONCE (img-a -> img-b, not skipping to img-c).
          expect(transport2.sentRequests.length, 1);
          expect(transport2.sentRequests.single.assetId, 'img-b');
          expect(scheduler2.laneOf('p1')!.historyFor('t1').lastCompletedAssetId, 'img-b');
          expect(
            scheduler2.laneOf('p1')!.nextDeadlineUtc,
            t0.add(const Duration(minutes: 60)),
          );
          expect(
            scheduler2.events.whereType<MissedSlotsSkippedEvent>().single.missedCount,
            4,
          );

          // Repeated ticks before 11:00 do nothing (zero double advancement).
          clock.advance(const Duration(minutes: 2));
          await scheduler2.tick();
          expect(transport2.sentRequests.length, 1);
        },
      );

      test(
        'backward and forward clock jumps cause zero catch-up burst, double advancement, or starvation',
        () async {
          final clock = FakePlaylistClock(t0);
          final assetStore = _seedThreeAssets();
          final transport = _ScriptedTransport();
          final stateStore = InMemoryPlaylistStateStore();
          final gate = _newAdmissionGate();

          final scheduler = PlaylistScheduler(
            clock: clock,
            assetStore: assetStore,
            transport: transport,
            stateStore: stateStore,
            admissionGate: gate,
            targetProfiles: {'t1': _monoProfile},
          );
          scheduler.registerPlaylist(
            const PlaylistDefinition(
              id: 'p1',
              assetIds: ['img-a', 'img-b', 'img-c'],
              targetIds: ['t1'],
              interval: Duration(minutes: 10),
              playbackMode: PlaylistPlaybackMode.ordered,
            ),
          );

          await scheduler.play('p1', triggerImmediately: true);
          expect(transport.sentRequests.length, 1);
          expect(scheduler.laneOf('p1')!.historyFor('t1').lastCompletedAssetId, 'img-a');

          // Small backward jump within interval (10:05 -> 10:02): no early fire, no double advancement.
          clock.setNow(t0.add(const Duration(minutes: 5)));
          await scheduler.tick();
          clock.setNow(t0.add(const Duration(minutes: 2)));
          await scheduler.tick();
          expect(transport.sentRequests.length, 1);
          expect(
            scheduler.laneOf('p1')!.nextDeadlineUtc,
            t0.add(const Duration(minutes: 10)),
          );

          // Large backward jump beyond interval (10:02 -> 07:00): re-anchors without firing immediately!
          final jumpedBackTime = DateTime.utc(2026, 5, 1, 7, 0, 0);
          clock.setNow(jumpedBackTime);
          await scheduler.tick();
          expect(transport.sentRequests.length, 1);
          expect(scheduler.events.whereType<ClockAdjustedEvent>().length, 1);
          expect(
            scheduler.laneOf('p1')!.nextDeadlineUtc,
            jumpedBackTime.add(const Duration(minutes: 10)),
          );

          // Advance 10m from new anchor -> fires cleanly once with img-b (not starved for 3 hours!).
          clock.advance(const Duration(minutes: 10));
          await scheduler.tick();
          expect(transport.sentRequests.length, 2);
          expect(transport.sentRequests.last.assetId, 'img-b');

          // Large forward jump (+4 hours 25 minutes): fires ONCE with img-c, zero catch-up burst!
          clock.advance(const Duration(hours: 4, minutes: 25));
          await scheduler.tick();
          expect(transport.sentRequests.length, 3);
          expect(transport.sentRequests.last.assetId, 'img-c');
          expect(
            scheduler.laneOf('p1')!.nextDeadlineUtc,
            DateTime.utc(2026, 5, 1, 11, 40, 0),
          );

          // Additional tick right after forward jump -> zero double advancement.
          await scheduler.tick();
          expect(transport.sentRequests.length, 3);
        },
      );

      test(
        'manual mode, next(), slot expiry stale completion, and JSON round-trip',
        () async {
          final clock = FakePlaylistClock(t0);
          final assetStore = _seedThreeAssets();
          final stateStore = InMemoryPlaylistStateStore();
          final gate = _newAdmissionGate();
          final slowSlot1 = Completer<TransportSendOutcome>();
          var pExpCalls = 0;

          final transport = _ScriptedTransport(
            onSend: (req) {
              if (req.playlistId == 'p_exp' && ++pExpCalls == 1) {
                return slowSlot1.future;
              }
              return Future.value(TransportSendOutcome.refreshCompleted);
            },
          );

          final scheduler = PlaylistScheduler(
            clock: clock,
            assetStore: assetStore,
            transport: transport,
            stateStore: stateStore,
            admissionGate: gate,
            targetProfiles: {'t1': _monoProfile, 't2': _colorProfile},
          );

          // 1. PlaylistDefinition JSON round-trip preserves explicit false & overrides.
          const originalDef = PlaylistDefinition(
            id: 'p_manual',
            name: 'Manual Frame',
            assetIds: ['img-a', 'img-b', 'img-c'],
            targetIds: ['t2'],
            scheduleScope: PlaylistScheduleScope.independentPerTag,
            interval: Duration(minutes: 15),
            perTargetIntervals: {'t2': Duration(minutes: 20)},
            playbackMode: PlaylistPlaybackMode.manual,
            groupSettings: ImageRenderOverrides(algorithm: 'atkinson'),
            imageOverrides: {
              'img-b': ImageRenderOverrides(
                crop: CropRect(left: 0.2, top: 0.1, width: 0.6, height: 0.7),
                autoContrast: false,
              ),
            },
          );
          final roundTripped = PlaylistDefinition.fromJson(originalDef.toJson());
          expect(roundTripped.id, originalDef.id);
          expect(roundTripped.playbackMode, PlaylistPlaybackMode.manual);
          expect(roundTripped.scheduleScope, PlaylistScheduleScope.independentPerTag);
          expect(roundTripped.perTargetIntervals['t2'], const Duration(minutes: 20));
          expect(roundTripped.imageOverrides['img-b']!.autoContrast, isFalse);
          expect(roundTripped.imageOverrides['img-b']!.crop, originalDef.imageOverrides['img-b']!.crop);

          scheduler.registerPlaylist(roundTripped);
          await scheduler.play('p_manual');

          // Manual mode never auto-advances on tick.
          clock.advance(const Duration(hours: 1));
          await scheduler.tick();
          expect(transport.sentRequests, isEmpty);

          // Explicit select + sendNow + next() work cleanly in manual mode.
          scheduler.selectAsset('p_manual', 'img-b', targetId: 't2');
          await scheduler.sendNow('p_manual', targetId: 't2');
          final manualLaneId = PlaylistScheduler.targetLaneId('p_manual', 't2');
          expect(scheduler.laneOf(manualLaneId)!.historyFor('t2').lastCompletedAssetId, 'img-b');

          await scheduler.next('p_manual', targetId: 't2');
          expect(scheduler.laneOf(manualLaneId)!.historyFor('t2').lastCompletedAssetId, 'img-a');

          // 2. Slot expiry cancels in-flight attempt from previous slot and rejects late completion.
          scheduler.registerPlaylist(
            const PlaylistDefinition(
              id: 'p_exp',
              assetIds: ['img-a', 'img-b', 'img-c'],
              targetIds: ['t1'],
              interval: Duration(minutes: 10),
              playbackMode: PlaylistPlaybackMode.ordered,
            ),
          );
          final slot1Future = scheduler.play('p_exp', triggerImmediately: true);
          await Future<void>.delayed(Duration.zero);

          // Slot 2 becomes due while slot 1 is still in flight.
          clock.advance(const Duration(minutes: 10));
          await scheduler.tick();
          expect(scheduler.laneOf('p_exp')!.historyFor('t1').lastCompletedAssetId, 'img-b');

          // Late completion from slot 1 arrives -> MUST be ignored as stale (lastCompleted stays img-b!).
          slowSlot1.complete(TransportSendOutcome.refreshCompleted);
          await slot1Future;
          expect(scheduler.laneOf('p_exp')!.historyFor('t1').lastCompletedAssetId, 'img-b');
          expect(
            scheduler.events.whereType<StaleCompletionIgnoredEvent>().any(
              (e) => e.laneId == 'p_exp',
            ),
            isTrue,
          );
        },
      );
    },
  );
}
