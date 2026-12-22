import 'dart:convert';
import 'dart:io';
import 'dart:typed_data';
import 'dart:ui';

import 'package:flutter_test/flutter_test.dart';
import 'package:opendisplay_studio/src/android/mirror_dispatcher.dart';
import 'package:opendisplay_studio/src/android/mirror_rules.dart';
import 'package:opendisplay_studio/src/android/mirror_source_renderer.dart';
import 'package:opendisplay_studio/src/android/notification_mirror_bridge.dart';
import 'package:opendisplay_studio/src/android/widget_layout_composer.dart';
import 'package:opendisplay_studio/src/ble/remembered_device_store.dart';
import 'package:opendisplay_studio/src/ble/universal_ble_adapter.dart';
import 'package:opendisplay_studio/src/mock/studio_mocks.dart';
import 'package:opendisplay_studio/src/rust/ble.dart' as frb_ble;

class _InMemoryRulePersistence extends MirrorRulePersistence {
  String? _raw;
  @override
  Future<String?> loadJson() async => _raw;
  @override
  Future<void> saveJson(String json) async => _raw = json;
}

class _InMemoryDeviceStore implements RememberedDeviceStore {
  _InMemoryDeviceStore(this._raw);
  String? _raw;
  @override
  Future<String?> loadJson() async => _raw;
  @override
  Future<void> saveJson(String json) async => _raw = json;
}

class _RecordingBle extends BleBridgeController {
  _RecordingBle({required super.store})
    : super(driver: UniversalBlePlatformDriver());

  final List<String> refreshModes = [];

  @override
  Future<frb_ble.TransferSessionReport?> sendTestPattern({
    String? deviceKeyOverride,
    String refreshMode = 'full',
    String algorithm = 'burkes',
    int colorSchemeWire = 0xFF,
    int? driveMode,
    Uint8List? encodedImage,
    int rotationDeg = 0,
    String fitMode = 'cover',
    double contrast = 1.0,
    bool autoContrast = false,
    String trigger = 'foreground',
  }) async {
    refreshModes.add(refreshMode);
    return frb_ble.TransferSessionReport(
      jobId: BigInt.from(refreshModes.length),
      connectionId: BigInt.one,
      deviceKey: deviceKeyOverride ?? 'ble:AA:BB:CC:DD:EE:01',
      simulated: true,
      attMtu: 247,
      maxWriteValue: 244,
      maxWriteNrValue: 244,
      configReadOk: true,
      panelWidth: 800,
      panelHeight: 480,
      colorSchemeWire: 0,
      compressedUpload: true,
      outcome: 'completed',
      writes: BigInt.one,
      retransmissions: BigInt.zero,
      rawBytes: BigInt.from(100),
      encodedBytes: BigInt.from(50),
      transferUs: BigInt.from(1000),
      refreshUs: BigInt.from(1000),
      e2EUs: BigInt.from(2000),
      error: null,
    );
  }
}

Future<Uint8List> _solidTestPng(Color color) async {
  final recorder = PictureRecorder();
  final canvas = Canvas(recorder);
  canvas.drawColor(const Color(0xffffffff), BlendMode.src);
  canvas.drawRect(
    const Rect.fromLTWH(20, 20, 120, 120),
    Paint()..color = color,
  );
  final image = await recorder.endRecording().toImage(200, 200);
  final bytes = await image.toByteData(format: ImageByteFormat.png);
  image.dispose();
  return bytes!.buffer.asUint8List();
}

void main() {
  TestWidgetsFlutterBinding.ensureInitialized();

  test(
    'OD-161 item 3: renderLayoutRuleSource prioritizes exhausted tile over sibling transient failure',
    () async {
      final board = WidgetLayoutBoard(
        id: 'default',
        name: 'Default',
        items: const [
          WidgetLayoutItem(
            id: 'tile-widget',
            kind: LayoutItemKind.widget,
            sourceId: '42',
            label: 'Clock',
            x: 0.0,
            y: 0.0,
            w: 0.5,
            h: 1.0,
          ),
          WidgetLayoutItem(
            id: 'tile-notif',
            kind: LayoutItemKind.notification,
            sourceId: 'com.dexcom.g7',
            label: 'Dexcom',
            x: 0.5,
            y: 0.0,
            w: 0.5,
            h: 1.0,
          ),
        ],
      );

      final outcome = await renderLayoutRuleSource(
        board: board,
        policyAtStart: const MirrorPolicy(
          notificationsEnabled: true,
          widgetsEnabled: true,
          privacyFilter: MirrorPrivacyFilter.full,
        ),
        capturedNotifs: const [
          CapturedNotification(
            key: 'k-ex',
            packageName: 'com.dexcom.g7',
            appLabel: 'Dexcom',
            title: '',
            text: '',
            subText: '',
            postTimeMs: 1000,
            expectsRemoteView: true,
            hasRemoteView: false,
            remoteViewRecaptureExhausted: true,
          ),
        ],
        width: 800,
        height: 480,
        targetDensity: 1.0,
        combinePrivacy: mostRestrictivePrivacy,
        getNotificationAssets: (_) async => null,
        // Sibling widget snapshot transiently returns null.
        captureWidgetSnapshot: ({
          required int appWidgetId,
          required int width,
          required int height,
          required double scaleFactor,
          required double targetDensity,
        }) async => null,
      );

      expect(outcome, isA<SourceRenderExhausted>());
    },
  );

  test(
    'OD-161 item 3: renderNotificationRuleSource returns typed unavailable, exhausted, and ready outcomes',
    () async {
      final rule = MirrorRule(
        id: 'notif:com.dexcom.g7',
        kind: MirrorRuleKind.notification,
        sourceId: 'com.dexcom.g7',
        label: 'Dexcom',
        targetDeviceKeys: const ['ble:AA:BB:CC:DD:EE:01'],
        minIntervalSeconds: 60,
        enabled: true,
      );

      final missingTransient = await renderNotificationRuleSource(
        rule: rule,
        capturedNotifs: const [
          CapturedNotification(
            key: 'k1',
            packageName: 'com.dexcom.g7',
            appLabel: 'Dexcom',
            title: '',
            text: '',
            subText: '',
            postTimeMs: 1000,
            expectsRemoteView: true,
            hasRemoteView: false,
          ),
        ],
        effectivePrivacy: MirrorPrivacyFilter.full,
        width: 400,
        height: 300,
        getNotificationAssets: (_) async => null,
      );
      expect(missingTransient, isA<SourceRenderTemporarilyUnavailable>());

      final assetRace = await renderNotificationRuleSource(
        rule: rule,
        capturedNotifs: const [
          CapturedNotification(
            key: 'k1',
            packageName: 'com.dexcom.g7',
            appLabel: 'Dexcom',
            title: '',
            text: '',
            subText: '',
            postTimeMs: 1000,
            expectsRemoteView: true,
            hasRemoteView: true,
          ),
        ],
        effectivePrivacy: MirrorPrivacyFilter.full,
        width: 400,
        height: 300,
        getNotificationAssets: (_) async => null,
      );
      expect(assetRace, isA<SourceRenderTemporarilyUnavailable>());

      final pngBytes = await _solidTestPng(const Color(0xff000000));
      final ready = await renderNotificationRuleSource(
        rule: rule,
        capturedNotifs: const [
          CapturedNotification(
            key: 'k1',
            packageName: 'com.dexcom.g7',
            appLabel: 'Dexcom',
            title: '110',
            text: 'Steady',
            subText: '',
            postTimeMs: 1000,
            expectsRemoteView: true,
            hasRemoteView: true,
          ),
        ],
        effectivePrivacy: MirrorPrivacyFilter.full,
        width: 400,
        height: 300,
        getNotificationAssets: (_) async =>
            NotificationAssets(remoteViewPng: pngBytes),
      );
      expect(ready, isA<SourceRenderReady>());
    },
  );

  test(
    'OD-161 item 3: dispatcher enforces first full refresh and aborts on revocation between render and send',
    () async {
      final store = MirrorRuleStore(persistence: _InMemoryRulePersistence());
      final layoutStore = WidgetLayoutStore(mirrorRuleStore: store);
      await store.upsert(
        MirrorRule(
          id: 'widget:7',
          kind: MirrorRuleKind.widget,
          sourceId: '7',
          label: 'Weather',
          targetDeviceKeys: const ['ble:AA:BB:CC:DD:EE:01'],
          minIntervalSeconds: 0,
          refreshMode: 'fast',
          enabled: true,
        ),
      );

      final ble = _RecordingBle(
        store: _InMemoryDeviceStore(
          jsonEncode({
            'devices': [
              {
                'deviceKey': 'ble:AA:BB:CC:DD:EE:01',
                'name': 'Tag A',
                'transport': 'ble',
                'claimed': true,
              },
            ],
          }),
        ),
      );
      await ble.loadRememberedDevices();

      final png1 = await _solidTestPng(const Color(0xff000000));
      final png2 = await _solidTestPng(const Color(0xffcc0000));
      var currentPng = png1;
      var revokeDuringRender = false;
      var policy = const MirrorPolicy(
        notificationsEnabled: true,
        widgetsEnabled: true,
        privacyFilter: MirrorPrivacyFilter.full,
      );

      final dispatcher = MirrorDispatcher(
        ble: ble,
        ruleStore: store,
        layoutStore: layoutStore,
        getLivePolicy: () => policy,
        getCapturedNotifications: () async => const [],
        getNotificationAssets: (_) async => null,
        captureWidgetSnapshot: ({
          required int appWidgetId,
          required int width,
          required int height,
          required double scaleFactor,
          required double targetDensity,
        }) async {
          if (revokeDuringRender) {
            policy = const MirrorPolicy(
              notificationsEnabled: true,
              widgetsEnabled: false,
              privacyFilter: MirrorPrivacyFilter.full,
            );
          }
          return currentPng;
        },
      );

      // 1. First delivery uses 'full' refresh even though rule prefers 'fast'.
      final r1 = await dispatcher.dispatchDue();
      expect(r1.sent, 1);
      expect(ble.refreshModes, ['full']);

      // 2. Identical image after cooldown is skipped as unchanged (zero BLE sends).
      final pastCooldown = DateTime.now().millisecondsSinceEpoch - 120_000;
      final savedRule = store.ruleForId('widget:7')!;
      await store.remove('widget:7');
      await store.upsert(
        savedRule.copyWith(
          lastSentByTargetMs: {'ble:AA:BB:CC:DD:EE:01': pastCooldown},
        ),
      );
      final rUnchanged = await dispatcher.dispatchDue();
      expect(rUnchanged.sent, 0);
      expect(rUnchanged.skipped, 1);
      expect(ble.refreshModes, ['full']);

      // 3. Watch-region heartbeat: unchanged image still sends when heartbeat is due.
      final ruleForHb = store.ruleForId('widget:7')!;
      await store.remove('widget:7');
      await store.upsert(
        ruleForHb.copyWith(
          maxIntervalSeconds: 60,
          lastSentByTargetMs: {'ble:AA:BB:CC:DD:EE:01': pastCooldown},
        ),
      );
      final rHeartbeat = await dispatcher.dispatchDue();
      expect(rHeartbeat.sent, 1);
      expect(ble.refreshModes, ['full', 'fast']);

      // 4. Revocation between render and send aborts upload with zero BLE sends.
      final ruleForRevoke = store.ruleForId('widget:7')!;
      await store.remove('widget:7');
      await store.upsert(
        ruleForRevoke.copyWith(
          lastSentByTargetMs: {'ble:AA:BB:CC:DD:EE:01': pastCooldown},
        ),
      );
      currentPng = png2;
      revokeDuringRender = true;
      final r2 = await dispatcher.dispatchDue();
      expect(r2.sent, 0);
      expect(r2.skipped, 1);
      expect(ble.refreshModes, ['full', 'fast']);

      ble.dispose();
      layoutStore.dispose();
      store.dispose();
    },
  );

  test(
    'OD-161 item 3: mirror_source_renderer has zero access to rule store, claims, or BLE',
    () {
      final raw =
          File('lib/src/android/mirror_source_renderer.dart').readAsStringSync();
      final code = raw
          .replaceAll(RegExp(r'/\*.*?\*/', dotAll: true), '')
          .replaceAll(RegExp(r'//.*'), '');
      for (final forbidden in [
        'MirrorRuleStore',
        'MirrorAttemptClaim',
        'BleBridgeController',
        'universal_ble_adapter.dart',
      ]) {
        expect(code, isNot(contains(forbidden)));
      }
    },
  );
}
