// ignore_for_file: deprecated_member_use
import 'dart:math';
import 'dart:typed_data';

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:opendisplay_studio/src/android/foreground_mirror_scheduler.dart';
import 'package:opendisplay_studio/src/gallery/gallery.dart';

import 'support/rust_mirror_store_test_helper.dart';

class _ScheduledFakeTimer implements PlaylistTimerHandle, MirrorTimerHandle {
  _ScheduledFakeTimer({
    required this.fireAtUtc,
    required this.callback,
    required this.tag,
  });

  final DateTime fireAtUtc;
  final void Function() callback;
  final String tag;
  bool _active = true;

  @override
  bool get isActive => _active;

  @override
  void cancel() {
    _active = false;
  }

  void fire() {
    if (!_active) return;
    _active = false;
    callback();
  }
}

/// Deterministic virtual timer wheel backed by [FakePlaylistClock] that tracks
/// both [PlaylistRuntime] and [ForegroundMirrorScheduler] timers independently.
class _FakeTimerWheel {
  _FakeTimerWheel(this.clock);

  final FakePlaylistClock clock;
  final List<_ScheduledFakeTimer> _timers = [];

  PlaylistTimerHandle schedulePlaylist(
    Duration delay,
    void Function() callback,
  ) {
    final handle = _ScheduledFakeTimer(
      fireAtUtc: clock.nowUtc().add(delay),
      callback: callback,
      tag: 'playlist',
    );
    _timers.add(handle);
    return handle;
  }

  MirrorTimerHandle scheduleMirror(Duration delay, void Function() callback) {
    final handle = _ScheduledFakeTimer(
      fireAtUtc: clock.nowUtc().add(delay),
      callback: callback,
      tag: 'mirror',
    );
    _timers.add(handle);
    return handle;
  }

  List<_ScheduledFakeTimer> activeTimers({String? tag}) => _timers
      .where((t) => t.isActive && (tag == null || t.tag == tag))
      .toList(growable: false);

  /// Advances [clock] by [delta] and fires all active timers whose fire time
  /// is `<= now`, flushing microtasks between due fires.
  Future<void> advanceAndFire(Duration delta) async {
    final targetUtc = clock.nowUtc().add(delta);
    while (true) {
      final due =
          _timers
              .where((t) => t.isActive && !t.fireAtUtc.isAfter(targetUtc))
              .toList()
            ..sort((a, b) => a.fireAtUtc.compareTo(b.fireAtUtc));
      if (due.isEmpty) break;
      final next = due.first;
      clock.setNow(next.fireAtUtc);
      next.fire();
      await Future<void>.delayed(Duration.zero);
    }
    clock.setNow(targetUtc);
    await Future<void>.delayed(Duration.zero);
  }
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

const _targetA = TargetDisplayProfile(
  targetId: 'tag-alpha',
  width: 400,
  height: 300,
  colorSchemeWire: 0,
  supportsColor: false,
  supportsPartialRefresh: false,
  supportedAlgorithms: {'burkes', 'atkinson'},
);

const _targetB = TargetDisplayProfile(
  targetId: 'tag-beta',
  width: 800,
  height: 480,
  colorSchemeWire: 5,
  supportsColor: true,
  supportsPartialRefresh: true,
  supportedAlgorithms: {'burkes', 'dizzy'},
);

InMemoryGalleryAssetStore _seedAssets({String playlistId = 'pl-main'}) {
  final store = InMemoryGalleryAssetStore();
  for (final id in const ['img-a', 'img-b', 'img-c']) {
    store.retainBytes(
      assetId: id,
      bytes: Uint8List.fromList(id.codeUnits),
      playlistId: playlistId,
    );
  }
  return store;
}

PlaylistScheduler _createScheduler({
  required FakePlaylistClock clock,
  required PlaylistTransport transport,
  InMemoryGalleryAssetStore? assetStore,
  Random? random,
}) {
  final gate = RustTargetLeaseAdmissionGate();
  addTearDown(gate.dispose);
  return PlaylistScheduler(
    clock: clock,
    assetStore: assetStore ?? _seedAssets(),
    transport: transport,
    stateStore: InMemoryPlaylistStateStore(),
    admissionGate: gate,
    targetProfiles: const {'tag-alpha': _targetA, 'tag-beta': _targetB},
    random: random ?? Random(42),
  );
}

void main() {
  setUpAll(() async {
    await ensureTestRustLib();
  });

  final t0 = DateTime.utc(2026, 6, 1, 12, 0, 0);

  group('OD-151 Web & iOS ordered and shuffled schedules (mirroring absent)', () {
    for (final platform in const [
      StudioRuntimePlatform.web,
      StudioRuntimePlatform.ios,
    ]) {
      test(
        '${platform.displayName}: ordered playlist advances on local timer and '
        'collapses missed slots to one current slot on resume',
        () async {
          final clock = FakePlaylistClock(t0);
          final wheel = _FakeTimerWheel(clock);
          final transport = _ScriptedTransport();
          final caps = StudioPlatformConfig.forPlatform(platform);
          expect(caps.androidMirrorAvailable, isFalse);
          expect(caps.supportsBackgroundScheduling, isFalse);

          final scheduler = _createScheduler(
            clock: clock,
            transport: transport,
          );
          final runtime = PlaylistRuntime(
            scheduler: scheduler,
            clock: clock,
            capabilities: caps,
            timerFactory: wheel.schedulePlaylist,
          );
          addTearDown(runtime.dispose);

          runtime.registerPlaylist(
            const PlaylistDefinition(
              id: 'pl-main',
              name: 'Gallery Ordered',
              assetIds: ['img-a', 'img-b', 'img-c'],
              targetIds: ['tag-alpha'],
              interval: Duration(minutes: 2),
              playbackMode: PlaylistPlaybackMode.ordered,
            ),
          );

          await runtime.play('pl-main');
          expect(runtime.hasActiveTimer, isTrue);
          expect(runtime.armedDeadlineUtc, t0.add(const Duration(minutes: 2)));

          // Active foreground timing: two scheduled slots fire cleanly.
          await wheel.advanceAndFire(const Duration(minutes: 2));
          expect(transport.sentRequests.map((r) => r.assetId).toList(), [
            'img-a',
          ]);
          expect(runtime.armedDeadlineUtc, t0.add(const Duration(minutes: 4)));

          await wheel.advanceAndFire(const Duration(minutes: 2));
          expect(transport.sentRequests.map((r) => r.assetId).toList(), [
            'img-a',
            'img-b',
          ]);
          expect(runtime.armedDeadlineUtc, t0.add(const Duration(minutes: 6)));

          // Suspend app for 11 minutes (5 missed slots). Timer must be cancelled
          // and zero sends may occur while suspended.
          await runtime.handleLifecycleState(AppLifecycleState.paused);
          expect(runtime.isForegroundActive, isFalse);
          expect(runtime.hasActiveTimer, isFalse);
          expect(wheel.activeTimers(tag: 'playlist'), isEmpty);

          await wheel.advanceAndFire(const Duration(minutes: 11));
          expect(transport.sentRequests.length, 2);

          // Resume app: re-evaluates immediately, skips missed slots, runs ONE
          // current slot ('img-c'), and arms next future deadline cleanly.
          await runtime.handleLifecycleState(AppLifecycleState.resumed);
          expect(runtime.isForegroundActive, isTrue);
          expect(transport.sentRequests.map((r) => r.assetId).toList(), [
            'img-a',
            'img-b',
            'img-c',
          ]);
          expect(
            scheduler.events.whereType<MissedSlotsSkippedEvent>().length,
            1,
          );
          expect(runtime.armedDeadlineUtc, t0.add(const Duration(minutes: 16)));
          expect(runtime.hasActiveTimer, isTrue);
        },
      );

      test(
        '${platform.displayName}: shuffled playlist exhausts full cycle without '
        'repeats while active and resumes with one current slot',
        () async {
          final clock = FakePlaylistClock(t0);
          final wheel = _FakeTimerWheel(clock);
          final transport = _ScriptedTransport();
          final caps = StudioPlatformConfig.forPlatform(platform);

          final scheduler = _createScheduler(
            clock: clock,
            transport: transport,
            random: Random(7),
          );
          final runtime = PlaylistRuntime(
            scheduler: scheduler,
            clock: clock,
            capabilities: caps,
            timerFactory: wheel.schedulePlaylist,
          );
          addTearDown(runtime.dispose);

          runtime.registerPlaylist(
            const PlaylistDefinition(
              id: 'pl-main',
              name: 'Gallery Shuffled',
              assetIds: ['img-a', 'img-b', 'img-c'],
              targetIds: ['tag-alpha'],
              interval: Duration(minutes: 1),
              playbackMode: PlaylistPlaybackMode.shuffle,
            ),
          );

          await runtime.play('pl-main');

          // Run 3 active ticks -> full shuffle cycle without repeats.
          await wheel.advanceAndFire(const Duration(minutes: 3));
          final firstCycle = transport.sentRequests
              .map((r) => r.assetId)
              .toList();
          expect(firstCycle.length, 3);
          expect(firstCycle.toSet(), {'img-a', 'img-b', 'img-c'});

          // Suspend across 4 missed intervals, then resume -> exactly 1 send.
          await runtime.handleLifecycleState(AppLifecycleState.paused);
          await wheel.advanceAndFire(const Duration(minutes: 4, seconds: 30));
          expect(transport.sentRequests.length, 3);

          await runtime.handleLifecycleState(AppLifecycleState.resumed);
          expect(transport.sentRequests.length, 4);
          expect(runtime.timerWakeCount, 3);
          expect(runtime.hasActiveTimer, isTrue);
        },
      );
    }

    test(
      'runtime feeds earliest deadline across multiple playlists/lanes without '
      'duplicating scheduler policy',
      () async {
        final clock = FakePlaylistClock(t0);
        final wheel = _FakeTimerWheel(clock);
        final transport = _ScriptedTransport();
        final store = _seedAssets(playlistId: 'pl-fast');
        store.addReference(assetId: 'img-a', playlistId: 'pl-slow');
        store.addReference(assetId: 'img-b', playlistId: 'pl-slow');

        final scheduler = _createScheduler(
          clock: clock,
          transport: transport,
          assetStore: store,
        );
        final runtime = PlaylistRuntime(
          scheduler: scheduler,
          clock: clock,
          capabilities: StudioPlatformConfig.forPlatform(
            StudioRuntimePlatform.web,
          ),
          timerFactory: wheel.schedulePlaylist,
        );
        addTearDown(runtime.dispose);

        runtime.registerPlaylist(
          const PlaylistDefinition(
            id: 'pl-fast',
            assetIds: ['img-a', 'img-b'],
            targetIds: ['tag-alpha'],
            interval: Duration(minutes: 2),
            playbackMode: PlaylistPlaybackMode.ordered,
          ),
        );
        runtime.registerPlaylist(
          const PlaylistDefinition(
            id: 'pl-slow',
            assetIds: ['img-a', 'img-b'],
            targetIds: ['tag-beta'],
            interval: Duration(minutes: 5),
            playbackMode: PlaylistPlaybackMode.ordered,
          ),
        );

        await runtime.play('pl-slow');
        expect(runtime.armedDeadlineUtc, t0.add(const Duration(minutes: 5)));

        // Starting the faster playlist immediately pulls the armed deadline in.
        await runtime.play('pl-fast');
        expect(runtime.armedDeadlineUtc, t0.add(const Duration(minutes: 2)));
        expect(wheel.activeTimers(tag: 'playlist').length, 1);

        // At +2m -> pl-fast fires; next earliest is +4m (pl-fast).
        await wheel.advanceAndFire(const Duration(minutes: 2));
        expect(transport.sentRequests.map((r) => r.playlistId), ['pl-fast']);
        expect(runtime.armedDeadlineUtc, t0.add(const Duration(minutes: 4)));

        // At +4m -> pl-fast fires; next earliest is +5m (pl-slow).
        await wheel.advanceAndFire(const Duration(minutes: 2));
        expect(transport.sentRequests.map((r) => r.playlistId), [
          'pl-fast',
          'pl-fast',
        ]);
        expect(runtime.armedDeadlineUtc, t0.add(const Duration(minutes: 5)));

        // At +5m -> pl-slow fires; next earliest is +6m (pl-fast).
        await wheel.advanceAndFire(const Duration(minutes: 1));
        expect(transport.sentRequests.map((r) => r.playlistId), [
          'pl-fast',
          'pl-fast',
          'pl-slow',
        ]);
        expect(runtime.armedDeadlineUtc, t0.add(const Duration(minutes: 6)));
      },
    );
  });

  group(
    'OD-151 Desktop & Android foreground runtime + mirror independence',
    () {
      test(
        'Android foreground runtime: simultaneous mirror deadline, reschedule, '
        'or mirror hide cannot cancel a playlist wake',
        () async {
          final clock = FakePlaylistClock(t0);
          final wheel = _FakeTimerWheel(clock);
          final transport = _ScriptedTransport();
          final scheduler = _createScheduler(
            clock: clock,
            transport: transport,
          );

          final runtime = PlaylistRuntime(
            scheduler: scheduler,
            clock: clock,
            capabilities: StudioPlatformConfig.forPlatform(
              StudioRuntimePlatform.android,
              androidMirrorAvailable: true,
            ),
            timerFactory: wheel.schedulePlaylist,
          );
          addTearDown(runtime.dispose);

          var mirrorRuns = 0;
          final mirrorScheduler = ForegroundMirrorScheduler(
            clock: clock.nowUtc,
            timerFactory: wheel.scheduleMirror,
            onRunRequested: () async {
              mirrorRuns++;
              return null;
            },
          );
          addTearDown(mirrorScheduler.dispose);

          runtime.registerPlaylist(
            const PlaylistDefinition(
              id: 'pl-main',
              assetIds: ['img-a', 'img-b', 'img-c'],
              targetIds: ['tag-alpha'],
              interval: Duration(seconds: 60),
              playbackMode: PlaylistPlaybackMode.ordered,
            ),
          );

          await runtime.play('pl-main');
          expect(runtime.armedDeadlineUtc, t0.add(const Duration(seconds: 60)));

          // Arm a simultaneous mirror hard deadline at the exact same instant.
          mirrorScheduler.scheduleHardDeadline(const Duration(seconds: 60));
          expect(wheel.activeTimers(tag: 'playlist').length, 1);
          expect(wheel.activeTimers(tag: 'mirror').length, 1);

          // Even if mirror reschedules a debounced run or cancels/hides its own
          // timer, the playlist wake remains armed and untouched.
          mirrorScheduler.requestDebounced(delay: const Duration(seconds: 10));
          mirrorScheduler.onHidden();
          expect(wheel.activeTimers(tag: 'mirror'), isEmpty);
          expect(wheel.activeTimers(tag: 'playlist').length, 1);
          expect(runtime.armedDeadlineUtc, t0.add(const Duration(seconds: 60)));

          // Re-enable mirror at the exact same deadline and advance to +60s:
          // BOTH mirror and playlist fire independently without interference.
          mirrorScheduler.onResumed(settleDelay: const Duration(seconds: 60));
          await wheel.advanceAndFire(const Duration(seconds: 60));

          expect(mirrorRuns, 1);
          expect(transport.sentRequests.map((r) => r.assetId).toList(), [
            'img-a',
          ]);
          expect(
            runtime.armedDeadlineUtc,
            t0.add(const Duration(seconds: 120)),
          );
        },
      );

      for (final desktopPlatform in const [
        StudioRuntimePlatform.macos,
        StudioRuntimePlatform.windows,
        StudioRuntimePlatform.linux,
      ]) {
        test(
          '${desktopPlatform.displayName} desktop runtime runs without Android '
          'mirroring and reports desktop capabilities accurately',
          () async {
            final clock = FakePlaylistClock(t0);
            final wheel = _FakeTimerWheel(clock);
            final transport = _ScriptedTransport();
            final caps = StudioPlatformConfig.forPlatform(desktopPlatform);
            expect(caps.androidMirrorAvailable, isFalse);
            expect(caps.supportsBackgroundScheduling, isTrue);
            expect(caps.supportsTransport(PlaylistTransportKind.ble), isTrue);
            expect(
              caps.supportsTransport(PlaylistTransportKind.threadTcp),
              isTrue,
            );
            expect(
              caps.supportsTransport(PlaylistTransportKind.serialUsb),
              isTrue,
            );
            expect(
              caps.supportsTransport(PlaylistTransportKind.webBluetooth),
              isFalse,
            );

            final scheduler = _createScheduler(
              clock: clock,
              transport: transport,
            );
            final runtime = PlaylistRuntime(
              scheduler: scheduler,
              clock: clock,
              capabilities: caps,
              timerFactory: wheel.schedulePlaylist,
            );
            addTearDown(runtime.dispose);

            runtime.registerPlaylist(
              const PlaylistDefinition(
                id: 'pl-main',
                assetIds: ['img-a', 'img-b'],
                targetIds: ['tag-alpha'],
                interval: Duration(minutes: 5),
                playbackMode: PlaylistPlaybackMode.ordered,
              ),
            );

            await runtime.play('pl-main');
            await wheel.advanceAndFire(const Duration(minutes: 5));
            expect(transport.sentRequests.map((r) => r.assetId).toList(), [
              'img-a',
            ]);
          },
        );
      }
    },
  );

  group(
    'OD-151 Platform adapter verification (physical vs simulator vs scripted)',
    () {
      test(
        'verifies sends through each supported platform adapter, blocks '
        'unsupported transports, and keeps evidence kinds distinct',
        () async {
          final clock = FakePlaylistClock(t0);
          final allRecords = <PlatformSendVerificationRecord>[];

          Future<void> runAdapterCase({
            required StudioRuntimePlatform platform,
            required PlaylistTransportKind transportKind,
            required VerificationEvidenceKind evidenceKind,
            required bool expectSupported,
            bool webBluetoothAvailable = false,
          }) async {
            final caps = StudioPlatformConfig.forPlatform(
              platform,
              webBluetoothAvailable: webBluetoothAvailable,
            );
            final delegate = _ScriptedTransport();
            final adapter = PlatformAdapterPlaylistTransport(
              capabilities: caps,
              transportKind: transportKind,
              evidenceKind: evidenceKind,
              delegate: delegate,
              clock: clock,
            );
            final scheduler = _createScheduler(
              clock: clock,
              transport: adapter,
            );
            final runtime = PlaylistRuntime(
              scheduler: scheduler,
              clock: clock,
              capabilities: caps,
              adapterTransport: adapter,
            );
            addTearDown(runtime.dispose);

            runtime.registerPlaylist(
              const PlaylistDefinition(
                id: 'pl-main',
                assetIds: ['img-a'],
                targetIds: ['tag-alpha'],
                interval: Duration(minutes: 5),
                playbackMode: PlaylistPlaybackMode.ordered,
              ),
            );

            await runtime.sendNow('pl-main', assetId: 'img-a');

            expect(adapter.verificationRecords.length, 1);
            final rec = adapter.verificationRecords.single;
            expect(rec.platform, platform);
            expect(rec.transportKind, transportKind);
            expect(rec.evidenceKind, evidenceKind);

            if (expectSupported) {
              expect(rec.outcomeKind, TransportOutcomeKind.refreshCompleted);
              expect(delegate.sentRequests.length, 1);
            } else {
              expect(rec.outcomeKind, TransportOutcomeKind.failed);
              expect(delegate.sentRequests, isEmpty);
            }

            allRecords.add(rec);
          }

          // Supported platform adapters across distinct evidence kinds
          // (Web Bluetooth opt-in preview contract when OD-45 is enabled):
          await runAdapterCase(
            platform: StudioRuntimePlatform.web,
            transportKind: PlaylistTransportKind.webBluetooth,
            evidenceKind: VerificationEvidenceKind.scripted,
            expectSupported: true,
            webBluetoothAvailable: true,
          );
          await runAdapterCase(
            platform: StudioRuntimePlatform.ios,
            transportKind: PlaylistTransportKind.ble,
            evidenceKind: VerificationEvidenceKind.simulator,
            expectSupported: true,
          );
          await runAdapterCase(
            platform: StudioRuntimePlatform.android,
            transportKind: PlaylistTransportKind.ble,
            evidenceKind: VerificationEvidenceKind.physical,
            expectSupported: true,
          );
          await runAdapterCase(
            platform: StudioRuntimePlatform.linux,
            transportKind: PlaylistTransportKind.threadTcp,
            evidenceKind: VerificationEvidenceKind.physical,
            expectSupported: true,
          );

          // Unsupported transports must be rejected by the platform adapter
          // without calling the delegate (including default production Web
          // where OD-45 Web Bluetooth is honestly blocked until it lands):
          await runAdapterCase(
            platform: StudioRuntimePlatform.web,
            transportKind: PlaylistTransportKind.webBluetooth,
            evidenceKind: VerificationEvidenceKind.scripted,
            expectSupported: false,
          );
          await runAdapterCase(
            platform: StudioRuntimePlatform.web,
            transportKind: PlaylistTransportKind.threadTcp,
            evidenceKind: VerificationEvidenceKind.scripted,
            expectSupported: false,
          );
          await runAdapterCase(
            platform: StudioRuntimePlatform.ios,
            transportKind: PlaylistTransportKind.serialUsb,
            evidenceKind: VerificationEvidenceKind.simulator,
            expectSupported: false,
          );

          final physical = allRecords
              .where((r) => r.evidenceKind == VerificationEvidenceKind.physical)
              .toList();
          final simulator = allRecords
              .where(
                (r) => r.evidenceKind == VerificationEvidenceKind.simulator,
              )
              .toList();
          final scripted = allRecords
              .where((r) => r.evidenceKind == VerificationEvidenceKind.scripted)
              .toList();

          expect(physical.length, 2);
          expect(simulator.length, 2);
          expect(scripted.length, 3);
          expect(physical.every((r) => r.isRefreshCompleted), isTrue);
        },
      );
    },
  );

  group('OD-151 PlaylistScheduleScreen UI, lifecycle & delivery history', () {
    testWidgets(
      'displays platform card, background limitation banner, unsupported '
      'transports, editing, playback controls, and lastAttempted vs '
      'lastCompleted separation',
      (tester) async {
        final clock = FakePlaylistClock(t0);
        final wheel = _FakeTimerWheel(clock);
        final delegate = _ScriptedTransport();
        final caps = StudioPlatformConfig.forPlatform(
          StudioRuntimePlatform.web,
          webBluetoothAvailable: true,
        );
        final adapter = PlatformAdapterPlaylistTransport(
          capabilities: caps,
          transportKind: PlaylistTransportKind.webBluetooth,
          evidenceKind: VerificationEvidenceKind.scripted,
          delegate: delegate,
          clock: clock,
        );
        final scheduler = _createScheduler(clock: clock, transport: adapter);
        final runtime = PlaylistRuntime(
          scheduler: scheduler,
          clock: clock,
          capabilities: caps,
          adapterTransport: adapter,
          timerFactory: wheel.schedulePlaylist,
          bindWidgetsLifecycle: true,
        );
        addTearDown(runtime.dispose);

        runtime.registerPlaylist(
          const PlaylistDefinition(
            id: 'pl-main',
            name: 'Living Room Art',
            assetIds: ['img-a', 'img-b', 'img-c'],
            targetIds: ['tag-alpha'],
            interval: Duration(minutes: 5),
            playbackMode: PlaylistPlaybackMode.shuffle,
          ),
        );

        await tester.pumpWidget(
          MaterialApp(
            home: Scaffold(
              body: PlaylistScheduleScreen(
                runtime: runtime,
                playlistId: 'pl-main',
              ),
            ),
          ),
        );

        // Platform card, background limitation banner, and unsupported
        // transports are clearly visible.
        expect(find.byKey(const Key('playlist-platform-card')), findsOneWidget);
        expect(find.text('Platform: Web'), findsOneWidget);
        expect(find.text('Android mirroring absent'), findsOneWidget);
        expect(
          find.byKey(const Key('playlist-background-banner')),
          findsOneWidget,
        );
        expect(
          find.byKey(const Key('playlist-unsupported-transports')),
          findsOneWidget,
        );
        expect(
          find.byKey(const Key('transport-unsupported-threadTcp')),
          findsOneWidget,
        );

        // Edit playback mode to Ordered via UI.
        await tester.scrollUntilVisible(
          find.byKey(const Key('playlist-mode-ordered')),
          150,
        );
        await tester.tap(find.byKey(const Key('playlist-mode-ordered')));
        await tester.pump();
        expect(
          scheduler.playlistOf('pl-main')!.playbackMode,
          PlaylistPlaybackMode.ordered,
        );

        // Select 'img-b' manually and press Send now with transportAckOnly:
        // lastAttempted advances while lastCompleted remains 'none'.
        delegate.setHandler((_) async => TransportSendOutcome.transportAckOnly);
        await tester.scrollUntilVisible(
          find.byKey(const Key('playlist-asset-img-b')),
          150,
        );
        await tester.tap(find.byKey(const Key('playlist-asset-img-b')));
        await tester.pump();

        await tester.scrollUntilVisible(
          find.byKey(const Key('playlist-send-now-button')),
          -150,
        );
        await tester.tap(find.byKey(const Key('playlist-send-now-button')));
        await tester.pumpAndSettle();

        await tester.scrollUntilVisible(
          find.byKey(const Key('history-attempted-tag-alpha')),
          150,
        );
        final attemptedWidget = tester.widget<Text>(
          find.byKey(const Key('history-attempted-tag-alpha')),
        );
        final completedWidget = tester.widget<Text>(
          find.byKey(const Key('history-completed-tag-alpha')),
        );
        expect(attemptedWidget.data, contains('img-b'));
        expect(completedWidget.data, 'Last completed: none');
        expect(
          find.byKey(const Key('history-error-tag-alpha')),
          findsOneWidget,
        );

        // Now complete refresh on Next -> lastCompleted updates to 'img-a'.
        delegate.setHandler((_) async => TransportSendOutcome.refreshCompleted);
        await tester.scrollUntilVisible(
          find.byKey(const Key('playlist-next-button')),
          -150,
        );
        await tester.tap(find.byKey(const Key('playlist-next-button')));
        await tester.pumpAndSettle();

        await tester.scrollUntilVisible(
          find.byKey(const Key('history-completed-tag-alpha')),
          150,
        );
        final updatedCompleted = tester.widget<Text>(
          find.byKey(const Key('history-completed-tag-alpha')),
        );
        expect(updatedCompleted.data, contains('img-a'));

        // Verification card keeps scripted count separate from physical/simulator.
        await tester.scrollUntilVisible(
          find.byKey(const Key('playlist-verification-counts')),
          200,
        );
        expect(
          find.text('Physical: 0 · Simulator: 0 · Scripted: 2'),
          findsOneWidget,
        );

        // Play, suspend via real WidgetsBinding lifecycle event, advance clock
        // past 3 intervals, resume -> one current slot executes cleanly.
        await tester.scrollUntilVisible(
          find.byKey(const Key('playlist-play-button')),
          -200,
        );
        await tester.tap(find.byKey(const Key('playlist-play-button')));
        await tester.pump();
        expect(runtime.hasActiveTimer, isTrue);

        tester.binding.handleAppLifecycleStateChanged(AppLifecycleState.paused);
        await tester.pump();
        expect(runtime.hasActiveTimer, isFalse);

        clock.advance(const Duration(minutes: 16));
        final sendsBeforeResume = delegate.sentRequests.length;
        tester.binding.handleAppLifecycleStateChanged(
          AppLifecycleState.resumed,
        );
        await tester.pumpAndSettle();

        expect(delegate.sentRequests.length, sendsBeforeResume + 1);
        expect(runtime.hasActiveTimer, isTrue);

        // Pause via UI cancels active timer.
        await tester.tap(find.byKey(const Key('playlist-pause-button')));
        await tester.pump();
        expect(runtime.hasActiveTimer, isFalse);
      },
    );
  });
}
