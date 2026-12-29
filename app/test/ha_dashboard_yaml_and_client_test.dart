// ignore_for_file: deprecated_member_use
import 'dart:convert';
import 'dart:typed_data';

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:http/http.dart' as http;
import 'package:http/testing.dart';
import 'package:opendisplay_studio/src/ble/universal_ble_adapter.dart';
import 'package:opendisplay_studio/src/ha/ha_connection_config.dart';
import 'package:opendisplay_studio/src/ha/ha_dashboard_controller.dart';
import 'package:opendisplay_studio/src/ha/ha_odl_composer_models.dart';
import 'package:opendisplay_studio/src/ha/ha_rest_client.dart';
import 'package:opendisplay_studio/src/ha/ha_yaml_generator.dart';
import 'package:opendisplay_studio/src/intake/image_intake.dart';
import 'package:opendisplay_studio/src/platform/studio_platform_config.dart';
import 'package:opendisplay_studio/src/platform/web_indexed_db.dart';
import 'package:opendisplay_studio/src/rust/odl_preview.dart' as frb_odl;
import 'package:opendisplay_studio/src/screens/automate_screen.dart';
import 'package:opendisplay_studio/src/shell/studio_playlist_host.dart';
import 'package:opendisplay_studio/src/theme/studio_theme.dart';
import 'package:opendisplay_studio/src/widgets/physical_epaper_preview.dart';

Future<frb_odl.OdlPreviewResponse> _fakeOdlRenderer(
  frb_odl.OdlPreviewRequest req,
) async {
  final rgba = Uint8List(req.width * req.height * 4);
  for (var i = 0; i < rgba.length; i += 4) {
    rgba[i] = 0xF8;
    rgba[i + 1] = 0xF6;
    rgba[i + 2] = 0xF1;
    rgba[i + 3] = 0xFF;
  }
  return frb_odl.OdlPreviewResponse(
    width: req.width,
    height: req.height,
    rgba: rgba,
    renderedElements: req.elements.length,
  );
}

void main() {
  group('RedactedHaToken & HaConnectionStore', () {
    test('never leaks LLAT secret in toString or diagnostic map', () {
      const secret = 'eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.SUPER_SECRET_TOKEN';
      const token = RedactedHaToken(secret);
      const config = HaConnectionConfig(
        baseUrl: 'http://homeassistant.local:8123',
        token: token,
        defaultHaDeviceId: '8f3c2a1b9d4e5f60718293a4b5c6d7e8',
      );

      expect(token.toString(), 'RedactedHaToken(***)');
      expect(token.toString(), isNot(contains(secret)));
      expect(config.toString(), isNot(contains(secret)));
      expect(
        config.toRedactedDiagnosticMap().toString(),
        isNot(contains(secret)),
      );
      expect(token.authorizationHeaderValue, 'Bearer $secret');
    });

    test(
      'persists and clears config in WebBlobKvStore (IndexedDB contract)',
      () async {
        final kv = InMemoryWebBlobKvStore();
        final store = StudioHaConnectionStore(kvStore: kv);
        expect(await store.load(), isNull);

        const saved = HaConnectionConfig(
          baseUrl: 'https://ha.example.com',
          token: RedactedHaToken('llat_secret_123'),
          defaultHaDeviceId: 'dev_abc123',
        );
        await store.save(saved);

        final loaded = await store.load();
        expect(loaded, saved);

        await store.clear();
        expect(await store.load(), isNull);
      },
    );

    test('validates base URL and warns on HTTPS -> HTTP mixed content', () {
      final ok = validateHaBaseUrl(
        'http://homeassistant.local:8123///',
        browserOrigin: 'https://studio.rodie.dev',
      );
      expect(ok.isValid, isTrue);
      expect(ok.normalizedUrl, 'http://homeassistant.local:8123');
      expect(ok.warning, contains('mixed-content'));

      final bad = validateHaBaseUrl('ftp://homeassistant.local');
      expect(bad.isValid, isFalse);
      expect(bad.error, isNotNull);
    });
  });

  group('HaRestClient', () {
    const config = HaConnectionConfig(
      baseUrl: 'http://homeassistant.local:8123/',
      token: RedactedHaToken('test_llat_token'),
    );

    test('verifies /api/, fetches /api/states, and discovers OpenDisplay device_ids', () async {
      final mock = MockClient((request) async {
        expect(request.headers['Authorization'], 'Bearer test_llat_token');
        if (request.url.path == '/api/') {
          return http.Response(jsonEncode({'message': 'API running.'}), 200);
        }
        if (request.url.path == '/api/states') {
          return http.Response(
            jsonEncode([
              {
                'entity_id': 'sensor.indoor_temperature',
                'state': '22.5',
                'attributes': {
                  'friendly_name': 'Indoor Temperature',
                  'unit_of_measurement': '°C',
                  'device_class': 'temperature',
                },
              },
              {
                'entity_id': 'weather.home',
                'state': 'sunny',
                'attributes': {
                  'friendly_name': 'Home Weather',
                  'temperature': 24,
                },
              },
            ]),
            200,
          );
        }
        if (request.url.path == '/api/template') {
          final body = jsonDecode(request.body) as Map<String, dynamic>;
          expect(
            body['template'],
            contains("integration_entities('opendisplay')"),
          );
          return http.Response(
            jsonEncode([
              {
                'device_id': '8f3c2a1b9d4e5f60718293a4b5c6d7e8',
                'name': 'Desk X4 Tag',
              },
              {
                'device_id': '8f3c2a1b9d4e5f60718293a4b5c6d7e8',
                'name': 'Desk X4 Tag',
              },
            ]),
            200,
          );
        }
        return http.Response('Not found', 404);
      });

      final client = HaRestClient(client: mock, isWeb: false);
      expect(await client.verifyConnection(config), 'API running.');

      final states = await client.fetchStates(config);
      expect(states.length, 2);
      expect(states.first.entityId, 'sensor.indoor_temperature');
      expect(states.first.formattedStateWithUnit, '22.5°C');
      expect(states.last.entityId, 'weather.home');
      expect(states.last.attributeValue('temperature'), 24);

      final devices = await client.discoverOpenDisplayDevices(config);
      expect(devices, const [
        HaOpenDisplayDevice(
          deviceId: '8f3c2a1b9d4e5f60718293a4b5c6d7e8',
          name: 'Desk X4 Tag',
        ),
      ]);
    });

    test('calls drawcustom?return_response and parses delivered vs queued + expires_at', () async {
      var callCount = 0;
      final mock = MockClient((request) async {
        expect(request.url.path, '/api/services/opendisplay/drawcustom');
        expect(
          request.url.queryParameters.containsKey('return_response'),
          isTrue,
        );
        final body = jsonDecode(request.body) as Map<String, dynamic>;
        expect(body['device_id'], ['dev_1']);
        expect(body['background'], 'white');
        expect(body['dither'], 'burkes');
        expect(body['refresh_type'], 'full');
        expect(body['measured_palette'], isTrue);
        expect(body['dry-run'], isFalse);
        expect(body['payload'], isA<List<dynamic>>());

        callCount++;
        if (callCount == 1) {
          return http.Response(
            jsonEncode({
              'service_response': {
                'status': 'delivered',
                'expires_at': null,
                'results': {
                  'dev_1': {'status': 'delivered'},
                },
              },
            }),
            200,
          );
        }
        return http.Response(
          jsonEncode({
            'service_response': {
              'status': 'queued',
              'expires_at': '2026-12-29T14:35:00+00:00',
              'results': {
                'dev_1': {
                  'status': 'queued',
                  'expires_at': '2026-12-29T14:35:00+00:00',
                },
              },
            },
          }),
          200,
        );
      });

      final client = HaRestClient(client: mock, isWeb: false);
      final r1 = await client.callDrawcustom(
        config,
        deviceIds: const ['dev_1'],
        payload: const [
          {'type': 'text', 'value': 'Hello', 'x': 10, 'y': 10},
        ],
      );
      expect(r1.isDelivered, isTrue);
      expect(r1.humanSummary, contains('Delivered immediately'));

      final r2 = await client.callDrawcustom(
        config,
        deviceIds: const ['dev_1'],
        payload: const [
          {'type': 'text', 'value': 'Hello', 'x': 10, 'y': 10},
        ],
      );
      expect(r2.isQueued, isTrue);
      expect(r2.expiresAt, '2026-12-29T14:35:00+00:00');
      expect(r2.humanSummary, contains('Queued in Home Assistant'));
    });

    test('classifies Web CORS fetch failure with copyable configuration.yaml snippet', () async {
      final mock = MockClient((_) async {
        throw http.ClientException('Failed to fetch');
      });
      final client = HaRestClient(
        client: mock,
        isWeb: true,
        browserOrigin: 'https://studio.rodie.dev',
      );

      await expectLater(
        () => client.verifyConnection(
          const HaConnectionConfig(
            baseUrl: 'https://ha.rodie.dev',
            token: RedactedHaToken('tok'),
          ),
        ),
        throwsA(
          isA<HaClientException>()
              .having((e) => e.kind, 'kind', HaErrorKind.corsOrNetwork)
              .having(
                (e) => e.corsConfigSnippet,
                'corsConfigSnippet',
                contains(
                  'cors_allowed_origins:\n    - "https://studio.rodie.dev"',
                ),
              ),
        ),
      );
    });
  });

  group('HaDrawcustomYamlGenerator', () {
    test('always double-quotes #RRGGBB hex colors and Jinja templates and never emits secrets', () {
      const elements = [
        HaOdlElement(
          id: 'e1',
          type: HaOdlElementType.text,
          x: 16,
          y: 16,
          entityId: 'sensor.indoor_temperature',
          suffix: '°C',
          size: 36,
          color: '#C82829',
        ),
        HaOdlElement(
          id: 'e2',
          type: HaOdlElementType.progressBar,
          x: 16,
          y: 68,
          xEnd: 220,
          yEnd: 88,
          entityId: 'sensor.x4_battery',
          fill: '#1D5BB5',
          outline: 'black',
          showPercentage: true,
        ),
        HaOdlElement(
          id: 'e3',
          type: HaOdlElementType.plot,
          x: 16,
          y: 104,
          xEnd: 384,
          yEnd: 280,
          entityId: 'sensor.indoor_temperature',
          color: '#C82829',
          plotDurationSec: 86400,
        ),
      ];

      final actionYaml = HaDrawcustomYamlGenerator.generate(
        elements: elements,
        deviceId: '8f3c2a1b9d4e5f60718293a4b5c6d7e8',
        mode: HaYamlMode.actionCall,
      );

      expect(actionYaml, contains('action: opendisplay.drawcustom'));
      expect(
        actionYaml,
        contains('device_id: 8f3c2a1b9d4e5f60718293a4b5c6d7e8'),
      );
      expect(
        actionYaml,
        contains('value: "{{ states(\'sensor.indoor_temperature\') }}°C"'),
      );
      expect(
        actionYaml,
        contains('progress: "{{ states(\'sensor.x4_battery\') | int(0) }}"'),
      );
      expect(actionYaml, contains('color: "#C82829"'));
      expect(actionYaml, contains('fill: "#1D5BB5"'));
      expect(actionYaml, isNot(contains('Authorization')));
      expect(actionYaml, isNot(contains('Bearer')));

      final autoYaml = HaDrawcustomYamlGenerator.generate(
        elements: elements,
        deviceId: '8f3c2a1b9d4e5f60718293a4b5c6d7e8',
        mode: HaYamlMode.fullAutomation,
      );
      expect(autoYaml, contains('triggers:'));
      expect(autoYaml, contains('- sensor.indoor_temperature'));
      expect(autoYaml, contains('- sensor.x4_battery'));
      expect(autoYaml, contains('actions:'));
    });
  });

  group('AutomateScreen & HaDashboardStudioScreen E2E', () {
    testWidgets(
      'AutomateScreen exposes Home Assistant tab on non-Android platforms with live preview, entity binding, YAML preview & drawcustom send',
      (tester) async {
        tester.view.physicalSize = const Size(1280, 900);
        tester.view.devicePixelRatio = 1.0;
        addTearDown(tester.view.resetPhysicalSize);

        frb_odl.OdlPreviewRequest? lastPreviewReq;
        final kv = InMemoryWebBlobKvStore();
        final store = StudioHaConnectionStore(kvStore: kv);
        await store.save(
          const HaConnectionConfig(
            baseUrl: 'http://homeassistant.local:8123',
            token: RedactedHaToken('live_test_token'),
          ),
        );

        final mockHttp = MockClient((request) async {
          if (request.url.path == '/api/') {
            return http.Response(jsonEncode({'message': 'API running.'}), 200);
          }
          if (request.url.path == '/api/states') {
            return http.Response(
              jsonEncode([
                {
                  'entity_id': 'sensor.indoor_temperature',
                  'state': '23.8',
                  'attributes': {
                    'friendly_name': 'Indoor Temperature',
                    'unit_of_measurement': '°C',
                  },
                },
                {
                  'entity_id': 'sensor.x4_battery',
                  'state': '91',
                  'attributes': {
                    'friendly_name': 'X4 Battery',
                    'unit_of_measurement': '%',
                  },
                },
              ]),
              200,
            );
          }
          if (request.url.path == '/api/template') {
            return http.Response(
              jsonEncode([
                {'device_id': 'ha_dev_x4_01', 'name': 'Study X4'},
              ]),
              200,
            );
          }
          if (request.url.path == '/api/services/opendisplay/drawcustom') {
            return http.Response(
              jsonEncode({
                'service_response': {
                  'status': 'queued',
                  'expires_at': '2026-12-29T18:00:00+00:00',
                  'results': {
                    'ha_dev_x4_01': {'status': 'queued'},
                  },
                },
              }),
              200,
            );
          }
          return http.Response('Not found', 404);
        });

        final haController = HaDashboardController(
          store: store,
          client: HaRestClient(client: mockHttp, isWeb: false),
          renderPreview: (req) async {
            lastPreviewReq = req;
            return _fakeOdlRenderer(req);
          },
          autoLoad: false,
        );
        addTearDown(haController.dispose);
        await tester.runAsync(() => haController.initialize());

        final intake = ImageIntakeController(
          driver: const NoopImageIntakeDriver(),
        );
        addTearDown(intake.dispose);
        final ble = BleBridgeController(
          driver: UniversalBlePlatformDriver(),
          simulated: true,
        );
        addTearDown(ble.dispose);
        final host = StudioPlaylistHost(
          platformConfig: StudioPlatformConfig.forPlatform(
            StudioRuntimePlatform.web,
          ),
          ble: ble,
          intake: intake,
          useInMemoryStoresOverride: true,
        );
        addTearDown(host.dispose);
        final playlistRuntime = host.ensureRuntime();

        await tester.pumpWidget(
          MaterialApp(
            theme: buildStudioTheme(),
            home: Scaffold(
              body: AutomateScreen(
                playlistRuntime: playlistRuntime,
                playlistId: StudioPlaylistHost.defaultPlaylistId,
                haController: haController,
              ),
            ),
          ),
        );
        await tester.pumpAndSettle();

        // Both Playlists and Home Assistant tabs exist even with androidMirror == null.
        expect(
          find.byKey(const ValueKey('automate_tab_playlists')),
          findsOneWidget,
        );
        expect(
          find.byKey(const ValueKey('automate_tab_home_assistant')),
          findsOneWidget,
        );

        await tester.tap(
          find.byKey(const ValueKey('automate_tab_home_assistant')),
        );
        await tester.pumpAndSettle();

        expect(find.byType(PhysicalEpaperPreview), findsOneWidget);
        expect(
          find.textContaining('Connected to homeassistant.local:8123'),
          findsOneWidget,
        );

        // Live entity state ('23.8°C') was substituted into the Rust ODL preview request.
        expect(lastPreviewReq, isNotNull);
        expect(lastPreviewReq!.elements.any((e) => e.text == '23.8°C'), isTrue);

        // Toggle YAML preview and verify quoted Jinja template appears.
        final toggleYamlBtn = find.byKey(
          const ValueKey('ha_toggle_yaml_preview_btn'),
        );
        await tester.ensureVisible(toggleYamlBtn);
        await tester.tap(toggleYamlBtn);
        await tester.pumpAndSettle();
        expect(
          find.byKey(const ValueKey('ha_yaml_preview_box')),
          findsOneWidget,
        );
        expect(
          find.textContaining('action: opendisplay.drawcustom'),
          findsOneWidget,
        );

        // 1-tap send via Home Assistant reports queued status.
        final sendBtn = find.byKey(const ValueKey('ha_send_drawcustom_btn'));
        await tester.ensureVisible(sendBtn);
        await tester.tap(sendBtn);
        await tester.pumpAndSettle();
        expect(find.byKey(const ValueKey('ha_send_ok_banner')), findsOneWidget);
        expect(
          find.textContaining('Queued in Home Assistant for next tag wake'),
          findsOneWidget,
        );
      },
    );
  });
}
