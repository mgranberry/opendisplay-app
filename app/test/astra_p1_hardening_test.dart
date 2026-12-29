// ignore_for_file: deprecated_member_use
import 'dart:async';
import 'dart:io';
import 'dart:typed_data';

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:http/http.dart' as http;
import 'package:http/testing.dart';
import 'package:opendisplay_studio/src/ha/ha_connection_config.dart';
import 'package:opendisplay_studio/src/ha/ha_connection_sheet.dart';
import 'package:opendisplay_studio/src/ha/ha_dashboard_controller.dart';
import 'package:opendisplay_studio/src/ha/ha_rest_client.dart';
import 'package:opendisplay_studio/src/intake/desktop_quick_input_io.dart';
import 'package:opendisplay_studio/src/platform/web_indexed_db.dart';
import 'package:opendisplay_studio/src/rust/odl_preview.dart' as frb_odl;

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
}
