// ignore_for_file: deprecated_member_use
import 'dart:async';
import 'dart:io';

import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:http/http.dart' as http;
import 'package:http/testing.dart';
import 'package:opendisplay_studio/src/android/android_intent_push_bridge.dart';
import 'package:opendisplay_studio/src/ble/universal_ble_adapter.dart';
import 'package:opendisplay_studio/src/gallery/playlist_models.dart';
import 'package:opendisplay_studio/src/gallery/web_indexed_db_stores.dart';
import 'package:opendisplay_studio/src/ha/ha_connection_config.dart';
import 'package:opendisplay_studio/src/ha/ha_connection_sheet.dart';
import 'package:opendisplay_studio/src/ha/ha_dashboard_controller.dart';
import 'package:opendisplay_studio/src/ha/ha_rest_client.dart';
import 'package:opendisplay_studio/src/intake/desktop_quick_input_io.dart';
import 'package:opendisplay_studio/src/intake/image_intake.dart';
import 'package:opendisplay_studio/src/platform/studio_platform_config.dart';
import 'package:opendisplay_studio/src/platform/web_indexed_db.dart';
import 'package:opendisplay_studio/src/rust/odl_preview.dart' as frb_odl;
import 'package:opendisplay_studio/src/shell/last_sent_preview_store.dart';
import 'package:opendisplay_studio/src/shell/studio_playlist_host.dart';

Future<frb_odl.OdlPreviewResponse> _stubPreviewRenderer(
  frb_odl.OdlPreviewRequest req,
) async {
  return frb_odl.OdlPreviewResponse(
    width: req.width,
    height: req.height,
    rgba: Uint8List(req.width * req.height * 4),
    renderedElements: req.elements.length,
  );
}

class _NoopBleDriver implements BlePlatformDriver {
  const _NoopBleDriver();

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

void main() {
  group('P1-3: HA origin-bound saved bearer token', () {
    test(
      'canonicalHaOrigin normalizes scheme, host case, and default ports',
      () {
        expect(
          canonicalHaOrigin('HTTPS://HA.Example.COM/api'),
          'https://ha.example.com:443',
        );
        expect(
          canonicalHaOrigin('https://ha.example.com:443/'),
          'https://ha.example.com:443',
        );
        expect(
          canonicalHaOrigin('http://ha.example.com'),
          'http://ha.example.com:80',
        );
        expect(
          canonicalHaOrigin('http://ha.example.com:8123'),
          'http://ha.example.com:8123',
        );
        expect(canonicalHaOrigin('ftp://ha.example.com'), isNull);
      },
    );

    test('resolveHaTokenForTargetUrl refuses to reuse saved token when host, port, or scheme changes', () {
      const saved = HaConnectionConfig(
        baseUrl: 'https://ha.home.local:8123',
        token: RedactedHaToken('secret-ha-token'),
      );

      // Same canonical origin -> blank field reuses saved token.
      expect(
        resolveHaTokenForTargetUrl(
          targetBaseUrl: 'https://HA.HOME.LOCAL:8123',
          enteredToken: '',
          savedConfig: saved,
        ),
        saved.token,
      );

      // Changed host -> MUST NOT reuse saved token.
      expect(
        resolveHaTokenForTargetUrl(
          targetBaseUrl: 'https://attacker.example:8123',
          enteredToken: '',
          savedConfig: saved,
        ).isEmpty,
        isTrue,
      );

      // Changed port -> MUST NOT reuse saved token.
      expect(
        resolveHaTokenForTargetUrl(
          targetBaseUrl: 'https://ha.home.local:9999',
          enteredToken: '',
          savedConfig: saved,
        ).isEmpty,
        isTrue,
      );

      // HTTPS -> HTTP downgrade -> MUST NOT reuse saved token.
      expect(
        resolveHaTokenForTargetUrl(
          targetBaseUrl: 'http://ha.home.local:8123',
          enteredToken: '',
          savedConfig: saved,
        ).isEmpty,
        isTrue,
      );

      // Explicit fresh token for changed origin -> accepted.
      expect(
        resolveHaTokenForTargetUrl(
          targetBaseUrl: 'https://new-ha.local:8123',
          enteredToken: 'new-server-token',
          savedConfig: saved,
        ),
        const RedactedHaToken('new-server-token'),
      );
    });

    testWidgets(
      'HaConnectionDialog refuses to send saved bearer token when URL changes and token is left blank',
      (tester) async {
        final contactedUrls = <String>[];
        final mockHttp = MockClient((req) async {
          contactedUrls.add(req.url.toString());
          if (req.url.path == '/api/') {
            return http.Response('{"message":"API running."}', 200);
          }
          if (req.url.path == '/api/states') {
            return http.Response('[]', 200);
          }
          return http.Response('[]', 200);
        });

        final kv = InMemoryWebBlobKvStore();
        final store = StudioHaConnectionStore(kvStore: kv);
        final controller = HaDashboardController(
          store: store,
          client: HaRestClient(client: mockHttp),
          renderPreview: _stubPreviewRenderer,
          autoLoad: false,
        );
        addTearDown(controller.dispose);

        // Save an initial working connection.
        final initialOk = await tester.runAsync(
          () => controller.connectAndRefresh(
            const HaConnectionConfig(
              baseUrl: 'https://trusted-ha.local:8123',
              token: RedactedHaToken('super-secret-llat'),
            ),
          ),
        );
        expect(initialOk, isTrue);
        contactedUrls.clear();

        await tester.pumpWidget(
          MaterialApp(
            home: Scaffold(body: HaConnectionDialog(controller: controller)),
          ),
        );
        await tester.pumpAndSettle();

        // Change the URL to a different host while leaving token blank.
        await tester.enterText(
          find.byKey(const ValueKey('ha_base_url_field')),
          'http://evil-collector.local:8123',
        );
        await tester.pump();

        await tester.tap(find.byKey(const ValueKey('ha_connect_submit_btn')));
        await tester.pump();

        // Must show error and NEVER contact the new server with the old token!
        expect(contactedUrls, isEmpty);
        expect(find.textContaining('Server URL changed'), findsOneWidget);
      },
    );
  });

  group('P1-8: HaDashboardController epoch fencing vs disconnectAndForget', () {
    testWidgets(
      'in-flight connectAndRefresh cannot resurrect or re-persist credentials after disconnectAndForget()',
      (tester) async {
        await tester.runAsync(() async {
          final verifyGate = Completer<void>();
          final mockHttp = MockClient((req) async {
            if (req.url.path == '/api/') {
              await verifyGate.future;
              return http.Response('{"message":"API running."}', 200);
            }
            if (req.url.path == '/api/states') {
              return http.Response(
                '[{"entity_id":"sensor.temp","state":"22","attributes":{}}]',
                200,
              );
            }
            return http.Response('[]', 200);
          });

          final kv = InMemoryWebBlobKvStore();
          final store = StudioHaConnectionStore(kvStore: kv);
          const initialCfg = HaConnectionConfig(
            baseUrl: 'http://ha.local:8123',
            token: RedactedHaToken('forgotten-token'),
          );
          await store.save(initialCfg);

          final controller = HaDashboardController(
            store: store,
            client: HaRestClient(client: mockHttp),
            renderPreview: _stubPreviewRenderer,
            autoLoad: false,
          );
          addTearDown(controller.dispose);

          // Start a refresh that suspends at /api/.
          final staleRefresh = controller.connectAndRefresh(
            initialCfg,
            persist: true,
          );
          await Future<void>.delayed(Duration.zero);
          expect(controller.connectionStatus, isA<HaConnecting>());

          // User taps "Forget Token" while refresh is still in flight.
          await controller.disconnectAndForget();
          expect(controller.config, isNull);
          expect(controller.connectionStatus, isA<HaDisconnected>());
          expect(await store.load(), isNull);

          // Now the stale /api/ response arrives.
          verifyGate.complete();
          final refreshResult = await staleRefresh;
          expect(refreshResult, isFalse);

          // Credentials, entities, status, and durable store MUST stay cleared!
          expect(controller.config, isNull);
          expect(controller.entities, isEmpty);
          expect(controller.connectionStatus, isA<HaDisconnected>());
          expect(await store.load(), isNull);
        });
      },
    );
  });

  group('P1-10: Desktop clipboard bounded subprocess timeout & stdout cap', () {
    test('kills and reaps hanging subprocess on timeout', () async {
      final sw = Stopwatch()..start();
      final res = await runBoundedClipboardProcess(
        'sleep',
        const ['30'],
        timeout: const Duration(milliseconds: 150),
        maxStdoutBytes: 1024,
      );
      sw.stop();

      expect(res, isNotNull);
      expect(res!.timedOut, isTrue);
      expect(res.isOk, isFalse);
      expect(res.stdoutBytes, isEmpty);
      expect(sw.elapsedMilliseconds, lessThan(2000));
    }, skip: !Platform.isLinux && !Platform.isMacOS);

    test(
      'kills and reaps flooding subprocess when stdout exceeds byte cap',
      () async {
        final res = await runBoundedClipboardProcess(
          'yes',
          const ['AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA'],
          timeout: const Duration(seconds: 3),
          maxStdoutBytes: 1024,
        );

        expect(res, isNotNull);
        expect(res!.exceededCap, isTrue);
        expect(res.isOk, isFalse);
        expect(res.stdoutBytes, isEmpty);
      },
      skip: !Platform.isLinux && !Platform.isMacOS,
    );

    test('returns exact stdout bytes for normal bounded subprocess', () async {
      final res = await runBoundedClipboardProcess(
        'printf',
        const ['hello-clipboard'],
        timeout: const Duration(seconds: 2),
        maxStdoutBytes: 1024,
      );

      expect(res, isNotNull);
      expect(res!.isOk, isTrue);
      expect(String.fromCharCodes(res.stdoutBytes), 'hello-clipboard');
    }, skip: !Platform.isLinux && !Platform.isMacOS);
  });

  group('Astra R2 P1-3: AndroidIntentPushBridge cancelAndShutdown', () {
    testWidgets(
      'cancelAndShutdown invokes shutdown callback and rejects subsequent dispatches',
      (tester) async {
        const channel = MethodChannel('org.opendisplay.studio/intent_push_r2');
        final ble = BleBridgeController(
          driver: const _NoopBleDriver(),
          simulated: true,
        );
        final intake = ImageIntakeController(
          driver: const NoopImageIntakeDriver(),
        );
        final lastSent = LastSentPreviewStore();
        var shutdownCount = 0;

        final bridge = AndroidIntentPushBridge(
          ble: ble,
          intake: intake,
          lastSentStore: lastSent,
          onShowSnack: (_) {},
          channel: channel,
          onShutdownRequested: () => shutdownCount++,
        );
        addTearDown(() {
          bridge.dispose();
          ble.dispose();
          intake.dispose();
          lastSent.dispose();
        });

        bridge.start();
        const codec = StandardMethodCodec();

        final cancelEnvelope = await tester.binding.defaultBinaryMessenger
            .handlePlatformMessage(
              channel.name,
              codec.encodeMethodCall(
                const MethodCall('cancelAndShutdown', {'reason': 'timeout'}),
              ),
              (ByteData? reply) {
                expect(reply, isNotNull);
                expect(codec.decodeEnvelope(reply!), isTrue);
              },
            );
        expect(cancelEnvelope, isNotNull);
        expect(shutdownCount, 1);

        // Any dispatch arriving after cancelAndShutdown is rejected cleanly.
        await tester.binding.defaultBinaryMessenger.handlePlatformMessage(
          channel.name,
          codec.encodeMethodCall(
            const MethodCall('pushOdl', {
              'device_id': 'tag-1',
              'odl_json':
                  '{"elements":[{"type":"text","x":0,"y":0,"value":"hi"}]}',
            }),
          ),
          (ByteData? reply) {
            expect(reply, isNotNull);
            final decoded = codec.decodeEnvelope(reply!) as Map;
            expect(decoded['ok'], isFalse);
            expect(decoded['status'], 'cancelled');
          },
        );
      },
    );
  });

  group('Astra R2 P1-6: Cross-tab playlist merge & deletion tombstones', () {
    test('StudioPlaylistHost updates live scheduler after merge so subsequent Tab B edits keep Tab A playlists', () async {
      final sharedKv = InMemoryWebBlobKvStore();
      final webCfg = StudioPlatformConfig.forPlatform(
        StudioRuntimePlatform.web,
        webBluetoothAvailable: true,
      );
      final bleA = BleBridgeController(
        driver: const _NoopBleDriver(),
        simulated: true,
      );
      final bleB = BleBridgeController(
        driver: const _NoopBleDriver(),
        simulated: true,
      );
      final intakeA = ImageIntakeController(
        driver: const NoopImageIntakeDriver(),
      );
      final intakeB = ImageIntakeController(
        driver: const NoopImageIntakeDriver(),
      );
      final hostA = StudioPlaylistHost(
        platformConfig: webCfg,
        ble: bleA,
        intake: intakeA,
        webKvStore: sharedKv,
      );
      final hostB = StudioPlaylistHost(
        platformConfig: webCfg,
        ble: bleB,
        intake: intakeB,
        webKvStore: sharedKv,
      );
      addTearDown(() async {
        hostA.dispose();
        hostB.dispose();
        await bleA.close();
        await bleB.close();
        bleA.dispose();
        bleB.dispose();
        intakeA.dispose();
        intakeB.dispose();
      });

      // Both tabs hydrate the same initial snapshot.
      final runtimeA = hostA.ensureRuntime();
      await hostA.warmDurableDataDir();
      await hostA.flushWebStoresForTest();

      final runtimeB = hostB.ensureRuntime();
      await hostB.warmDurableDataDir();
      await hostB.flushWebStoresForTest();

      // Tab A creates playlist A.
      runtimeA.registerPlaylist(
        PlaylistDefinition(
          id: 'playlist-a',
          name: 'Tab A Playlist',
          assetIds: const ['asset-a1'],
          playbackMode: PlaylistPlaybackMode.manual,
          interval: const Duration(hours: 1),
          targetIds: const ['target-1'],
        ),
      );
      await hostA.flushWebStoresForTest();

      // Tab B creates playlist B -> merges {default, playlist-a, playlist-b}
      // AND reloads Tab B's live scheduler immediately!
      runtimeB.registerPlaylist(
        PlaylistDefinition(
          id: 'playlist-b',
          name: 'Tab B Playlist',
          assetIds: const ['asset-b1'],
          playbackMode: PlaylistPlaybackMode.manual,
          interval: const Duration(hours: 1),
          targetIds: const ['target-1'],
        ),
      );
      await hostB.flushWebStoresForTest();

      expect(runtimeB.scheduler.playlistOf('playlist-a'), isNotNull);
      expect(runtimeB.scheduler.playlistOf('playlist-b'), isNotNull);

      // Tab B edits playlist B AGAIN -> must NOT silently delete playlist A!
      runtimeB.updatePlaylist(
        runtimeB.scheduler
            .playlistOf('playlist-b')!
            .copyWith(
              name: 'Tab B Renamed',
              assetIds: const ['asset-b1', 'asset-b2'],
            ),
      );
      await hostB.flushWebStoresForTest();

      // Fresh reload verifies BOTH playlist-a and updated playlist-b survived.
      final verifierStore = IndexedDbPlaylistStateStore(kvStore: sharedKv);
      final restored = await verifierStore.hydrate();
      expect(restored, isNotNull);
      expect(restored!.playlists.containsKey('playlist-a'), isTrue);
      expect(restored.playlists['playlist-b']?.name, 'Tab B Renamed');
      expect(restored.playlists['playlist-b']?.assetIds, const [
        'asset-b1',
        'asset-b2',
      ]);
    });

    test(
      'stale tab edits never resurrect a playlist deleted by another tab',
      () async {
        final sharedKv = InMemoryWebBlobKvStore();
        final webCfg = StudioPlatformConfig.forPlatform(
          StudioRuntimePlatform.web,
          webBluetoothAvailable: true,
        );
        final bleA = BleBridgeController(
          driver: const _NoopBleDriver(),
          simulated: true,
        );
        final bleB = BleBridgeController(
          driver: const _NoopBleDriver(),
          simulated: true,
        );
        final intakeA = ImageIntakeController(
          driver: const NoopImageIntakeDriver(),
        );
        final intakeB = ImageIntakeController(
          driver: const NoopImageIntakeDriver(),
        );
        final hostA = StudioPlaylistHost(
          platformConfig: webCfg,
          ble: bleA,
          intake: intakeA,
          webKvStore: sharedKv,
        );
        final hostB = StudioPlaylistHost(
          platformConfig: webCfg,
          ble: bleB,
          intake: intakeB,
          webKvStore: sharedKv,
        );
        addTearDown(() async {
          hostA.dispose();
          hostB.dispose();
          await bleA.close();
          await bleB.close();
          bleA.dispose();
          bleB.dispose();
          intakeA.dispose();
          intakeB.dispose();
        });

        // Seed shared playlist before both tabs hydrate.
        final runtimeA = hostA.ensureRuntime();
        await hostA.warmDurableDataDir();
        runtimeA.registerPlaylist(
          PlaylistDefinition(
            id: 'shared-to-delete',
            name: 'Shared',
            assetIds: const ['a1'],
            playbackMode: PlaylistPlaybackMode.manual,
            interval: const Duration(hours: 1),
            targetIds: const ['target-1'],
          ),
        );
        await hostA.flushWebStoresForTest();

        final runtimeB = hostB.ensureRuntime();
        await hostB.warmDurableDataDir();
        await hostB.flushWebStoresForTest();
        expect(runtimeB.scheduler.playlistOf('shared-to-delete'), isNotNull);

        // Tab A deletes `shared-to-delete`.
        runtimeA.removePlaylist('shared-to-delete');
        await hostA.flushWebStoresForTest();

        // Stale Tab B (still holding `shared-to-delete`) creates another playlist.
        runtimeB.registerPlaylist(
          PlaylistDefinition(
            id: 'tab-b-only',
            name: 'Tab B Only',
            assetIds: const ['b1'],
            playbackMode: PlaylistPlaybackMode.manual,
            interval: const Duration(hours: 1),
            targetIds: const ['target-1'],
          ),
        );
        await hostB.flushWebStoresForTest();

        // `shared-to-delete` MUST NOT be resurrected in IndexedDB OR Tab B's scheduler!
        expect(runtimeB.scheduler.playlistOf('shared-to-delete'), isNull);
        expect(runtimeB.scheduler.playlistOf('tab-b-only'), isNotNull);

        final verifierStore = IndexedDbPlaylistStateStore(kvStore: sharedKv);
        final restored = await verifierStore.hydrate();
        expect(restored, isNotNull);
        expect(restored!.playlists.containsKey('shared-to-delete'), isFalse);
        expect(restored.playlists.containsKey('tab-b-only'), isTrue);
      },
    );
  });

  group('Astra R2 P1-7: Cross-tab HA credential non-resurrection', () {
    test('Tab B changing selectedDeviceId after Tab A Forget Token never resurrects credential', () async {
      final sharedKv = InMemoryWebBlobKvStore();
      final storeA = StudioHaConnectionStore(kvStore: sharedKv);
      final storeB = StudioHaConnectionStore(kvStore: sharedKv);

      const initialCfg = HaConnectionConfig(
        baseUrl: 'http://ha.local:8123',
        token: RedactedHaToken('secret-ha-token-12345'),
        defaultHaDeviceId: 'dev-1',
      );
      await storeA.save(initialCfg);

      final mockHttp = MockClient((req) async {
        if (req.url.path == '/api/') {
          return http.Response('{"message":"API running."}', 200);
        }
        if (req.url.path == '/api/states') {
          return http.Response('[]', 200);
        }
        return http.Response('[]', 200);
      });

      final tabA = HaDashboardController(
        store: storeA,
        client: HaRestClient(client: mockHttp),
        renderPreview: _stubPreviewRenderer,
        autoLoad: false,
      );
      final tabB = HaDashboardController(
        store: storeB,
        client: HaRestClient(client: mockHttp),
        renderPreview: _stubPreviewRenderer,
        autoLoad: false,
      );
      addTearDown(() {
        tabA.dispose();
        tabB.dispose();
      });

      // Both tabs initialize from the shared IndexedDB store.
      await tabA.initialize();
      await tabB.initialize();
      expect(
        tabA.config?.token.toLocalStorageSecret(),
        'secret-ha-token-12345',
      );
      expect(
        tabB.config?.token.toLocalStorageSecret(),
        'secret-ha-token-12345',
      );

      // Tab A selects "Forget Token" -> deletes ha_connection_v1.
      await tabA.disconnectAndForget();
      expect(await storeA.load(), isNull);

      // Tab B changes selectedDeviceId -> MUST NOT write stale credential back!
      tabB.setSelectedDeviceId('dev-2');
      // Allow serialized async store op to complete.
      await Future<void>.delayed(const Duration(milliseconds: 20));

      // Shared storage MUST remain empty, and Tab B MUST clear its stale config.
      expect(await storeA.load(), isNull);
      expect(tabB.config, isNull);
      expect(tabB.connectionStatus, isA<HaDisconnected>());
    });

    test('Tab B changing selectedDeviceId after Tab A rotates token never overwrites newer token', () async {
      final sharedKv = InMemoryWebBlobKvStore();
      final storeA = StudioHaConnectionStore(kvStore: sharedKv);
      final storeB = StudioHaConnectionStore(kvStore: sharedKv);

      const oldCfg = HaConnectionConfig(
        baseUrl: 'http://ha.local:8123',
        token: RedactedHaToken('old-token-aaaa'),
        defaultHaDeviceId: 'dev-1',
      );
      await storeA.save(oldCfg);

      final mockHttp = MockClient((req) async {
        if (req.url.path == '/api/') {
          return http.Response('{"message":"API running."}', 200);
        }
        if (req.url.path == '/api/states') {
          return http.Response('[]', 200);
        }
        return http.Response('[]', 200);
      });

      final tabB = HaDashboardController(
        store: storeB,
        client: HaRestClient(client: mockHttp),
        renderPreview: _stubPreviewRenderer,
        autoLoad: false,
      );
      addTearDown(tabB.dispose);

      await tabB.initialize();
      expect(tabB.config?.token.toLocalStorageSecret(), 'old-token-aaaa');

      // Tab A rotates to a brand-new token.
      const rotatedCfg = HaConnectionConfig(
        baseUrl: 'http://ha.local:8123',
        token: RedactedHaToken('new-token-bbbb'),
        defaultHaDeviceId: 'dev-1',
      );
      await storeA.save(rotatedCfg);

      // Tab B changes selectedDeviceId -> must NOT overwrite new-token-bbbb.
      tabB.setSelectedDeviceId('dev-3');
      await Future<void>.delayed(const Duration(milliseconds: 20));

      final persisted = await storeA.load();
      expect(persisted, isNotNull);
      expect(persisted!.token.toLocalStorageSecret(), 'new-token-bbbb');
      expect(persisted.defaultHaDeviceId, 'dev-1');
      expect(tabB.config, isNull);
      expect(tabB.connectionStatus, isA<HaDisconnected>());
    });
  });

  group(
    'Astra R3 P1-3: Single-tab back-to-back saveSnapshot serialization',
    () {
      test('back-to-back save() calls (pending -> in_flight) never trigger onMergedSnapshot or self-conflict', () async {
        final kv = InMemoryWebBlobKvStore();
        var mergeNotifications = 0;
        final store = IndexedDbPlaylistStateStore(
          kvStore: kv,
          onMergedSnapshot: (_) => mergeNotifications++,
        );
        await store.hydrate();

        final playlist = PlaylistDefinition(
          id: 'pl-1',
          name: 'Living Room',
          assetIds: const ['a1', 'a2'],
          playbackMode: PlaylistPlaybackMode.ordered,
          interval: const Duration(minutes: 15),
          targetIds: const ['tag-1'],
        );
        final lanePending = ScheduleLaneState(
          laneId: 'group:pl-1',
          playlistId: 'pl-1',
          targetIds: const ['tag-1'],
          status: PlaylistRunState.playing,
          activeSlot: ActiveSlotState(
            slotId: 1,
            assetId: 'a1',
            slotStartedAtUtc: DateTime.utc(2026, 1, 1, 12, 0),
            trigger: SlotTrigger.scheduled,
            targetStates: const {
              'tag-1': SlotTargetState(phase: SlotTargetPhase.pending),
            },
          ),
        );
        final laneInFlight = lanePending.copyWith(
          activeSlot: lanePending.activeSlot!.copyWith(
            targetStates: const {
              'tag-1': SlotTargetState(
                phase: SlotTargetPhase.inFlight,
                attemptId: 1,
                attemptCount: 1,
              ),
            },
          ),
        );

        final snapPending = PlaylistSchedulerSnapshot(
          nextSlotId: 2,
          nextAttemptId: 1,
          lanes: {'group:pl-1': lanePending},
          playlists: {'pl-1': playlist},
        );
        final snapInFlight = PlaylistSchedulerSnapshot(
          nextSlotId: 2,
          nextAttemptId: 2,
          lanes: {'group:pl-1': laneInFlight},
          playlists: {'pl-1': playlist},
        );

        // Simulate PlaylistScheduler dispatching a slot: two synchronous saves
        // back-to-back before the first IndexedDB write settles.
        store.save(snapPending);
        store.save(snapInFlight);
        await store.flush();

        // Must NOT mistake its own previous write for a cross-tab conflict!
        expect(mergeNotifications, 0);
        expect(store.revision, 2);

        final persisted = await IndexedDbPlaylistStateStore(kvStore: kv)
            .hydrate();
        expect(persisted, isNotNull);
        expect(
          persisted!
              .lanes['group:pl-1']
              ?.activeSlot
              ?.targetStates['tag-1']
              ?.phase,
          SlotTargetPhase.inFlight,
        );
      });
    },
  );

  group('Astra R3 P1-4: Cross-tab playlist asset removal, settings & lane pause merge', () {
    test('preserves remote asset removal, remote setting edit, and remote lane pause on concurrent save', () async {
      final sharedKv = InMemoryWebBlobKvStore();
      var clock = 1000;
      int nextClock() => clock += 100;

      final storeA = IndexedDbPlaylistStateStore(
        kvStore: sharedKv,
        clockMs: nextClock,
      );
      final storeB = IndexedDbPlaylistStateStore(
        kvStore: sharedKv,
        clockMs: nextClock,
      );
      await storeA.hydrate();

      final basePlaylist = PlaylistDefinition(
        id: 'pl-shared',
        name: 'Original Name',
        assetIds: const ['asset-x', 'asset-y'],
        playbackMode: PlaylistPlaybackMode.ordered,
        interval: const Duration(minutes: 10),
        targetIds: const ['tag-1'],
      );
      final baseLane = ScheduleLaneState(
        laneId: 'group:pl-shared',
        playlistId: 'pl-shared',
        targetIds: const ['tag-1'],
        status: PlaylistRunState.playing,
      );
      final baseSnap = PlaylistSchedulerSnapshot(
        nextSlotId: 1,
        nextAttemptId: 1,
        lanes: {'group:pl-shared': baseLane},
        playlists: {'pl-shared': basePlaylist},
      );
      storeA.save(baseSnap);
      await storeA.flush();

      // Both tabs hydrate the identical base snapshot.
      await storeB.hydrate();

      // Tab A removes `asset-x`, changes interval to 30m, and PAUSES the lane.
      final tabAPlaylist = basePlaylist.copyWith(
        assetIds: const ['asset-y'],
        interval: const Duration(minutes: 30),
      );
      final tabALane = baseLane.copyWith(status: PlaylistRunState.paused);
      storeA.save(
        PlaylistSchedulerSnapshot(
          nextSlotId: 1,
          nextAttemptId: 1,
          lanes: {'group:pl-shared': tabALane},
          playlists: {'pl-shared': tabAPlaylist},
        ),
      );
      await storeA.flush();

      // Stale Tab B renames the playlist while still holding `[asset-x, asset-y]`,
      // the old 10m interval, and the old `playing` lane state.
      final tabBPlaylist = basePlaylist.copyWith(name: 'Renamed by Tab B');
      storeB.save(
        PlaylistSchedulerSnapshot(
          nextSlotId: 1,
          nextAttemptId: 1,
          lanes: {'group:pl-shared': baseLane},
          playlists: {'pl-shared': tabBPlaylist},
        ),
      );
      await storeB.flush();

      // Fresh reload verifies ALL three remote changes survived alongside Tab B's rename:
      // 1) `asset-x` remains removed (not resurrected!)
      // 2) Tab A's 30m interval is preserved alongside Tab B's new name
      // 3) Tab A's lane pause is preserved (not undone by Tab B's stale playing lane!)
      final verifier = IndexedDbPlaylistStateStore(kvStore: sharedKv);
      final merged = await verifier.hydrate();
      expect(merged, isNotNull);
      final mergedPl = merged!.playlists['pl-shared']!;
      expect(mergedPl.assetIds, const ['asset-y']);
      expect(mergedPl.name, 'Renamed by Tab B');
      expect(mergedPl.interval, const Duration(minutes: 30));
      expect(merged.lanes['group:pl-shared']?.status, PlaylistRunState.paused);
    });
  });

  group('Astra R3 P1-5: Reconnecting with cached credential never resurrects forgotten token', () {
    testWidgets(
      'Tab B HaConnectionDialog reconnecting with blank token after Tab A Forget Token fails closed',
      (tester) async {
        final contactedUrls = <String>[];
        final mockHttp = MockClient((req) async {
          contactedUrls.add(req.url.toString());
          if (req.url.path == '/api/') {
            return http.Response('{"message":"API running."}', 200);
          }
          if (req.url.path == '/api/states') {
            return http.Response('[]', 200);
          }
          return http.Response('[]', 200);
        });

        final sharedKv = InMemoryWebBlobKvStore();
        final storeA = StudioHaConnectionStore(kvStore: sharedKv);
        final storeB = StudioHaConnectionStore(kvStore: sharedKv);

        const initialCfg = HaConnectionConfig(
          baseUrl: 'http://ha.local:8123',
          token: RedactedHaToken('secret-cached-llat'),
        );
        await tester.runAsync(() => storeA.save(initialCfg));

        final tabA = HaDashboardController(
          store: storeA,
          client: HaRestClient(client: mockHttp),
          renderPreview: _stubPreviewRenderer,
          autoLoad: false,
        );
        final tabB = HaDashboardController(
          store: storeB,
          client: HaRestClient(client: mockHttp),
          renderPreview: _stubPreviewRenderer,
          autoLoad: false,
        );
        addTearDown(() {
          tabA.dispose();
          tabB.dispose();
        });

        await tester.runAsync(() async {
          await tabA.initialize();
          await tabB.initialize();
        });
        expect(tabB.config?.token.toLocalStorageSecret(), 'secret-cached-llat');
        contactedUrls.clear();

        // Tab A forgets the token -> deletes ha_connection_v1 from IndexedDB.
        await tester.runAsync(() => tabA.disconnectAndForget());
        expect(await tester.runAsync(() => storeA.load()), isNull);

        // Tab B opens HaConnectionDialog and clicks Connect without entering a new token.
        await tester.pumpWidget(
          MaterialApp(
            home: Scaffold(body: HaConnectionDialog(controller: tabB)),
          ),
        );
        await tester.pumpAndSettle();

        await tester.tap(find.byKey(const ValueKey('ha_connect_submit_btn')));
        await tester.pumpAndSettle();

        // Must fail closed, clear Tab B's cached config, NEVER contact HA with the
        // revoked token, and NEVER resurrect ha_connection_v1 in IndexedDB!
        expect(contactedUrls, isEmpty);
        expect(tabB.config, isNull);
        expect(tabB.connectionStatus, isA<HaConnectionFailed>());
        expect(await tester.runAsync(() => storeA.load()), isNull);
        expect(find.textContaining('forgotten or changed'), findsOneWidget);
      },
    );

    test('in-flight cached-token reconnect fails closed if Tab A forgets token mid-request', () async {
      final verifyGate = Completer<void>();
      final mockHttp = MockClient((req) async {
        if (req.url.path == '/api/') {
          await verifyGate.future;
          return http.Response('{"message":"API running."}', 200);
        }
        if (req.url.path == '/api/states') {
          return http.Response('[]', 200);
        }
        return http.Response('[]', 200);
      });

      final sharedKv = InMemoryWebBlobKvStore();
      final storeA = StudioHaConnectionStore(kvStore: sharedKv);
      final storeB = StudioHaConnectionStore(kvStore: sharedKv);

      const initialCfg = HaConnectionConfig(
        baseUrl: 'http://ha.local:8123',
        token: RedactedHaToken('mid-flight-forgotten-llat'),
      );
      await storeA.save(initialCfg);

      final tabB = HaDashboardController(
        store: storeB,
        client: HaRestClient(client: mockHttp),
        renderPreview: _stubPreviewRenderer,
        autoLoad: false,
      );
      addTearDown(tabB.dispose);

      // Tab B starts cached-token reconnect while credential still exists.
      final reconnectFuture = tabB.connectAndRefresh(
        initialCfg,
        persist: true,
        usingCachedToken: true,
      );
      await Future<void>.delayed(const Duration(milliseconds: 10));

      // Tab A deletes the stored credential while Tab B's /api/ is in flight.
      await storeA.clear();
      verifyGate.complete();

      final ok = await reconnectFuture;
      expect(ok, isFalse);
      expect(tabB.config, isNull);
      expect(tabB.connectionStatus, isA<HaConnectionFailed>());
      expect(await storeA.load(), isNull);
    });
  });
}
