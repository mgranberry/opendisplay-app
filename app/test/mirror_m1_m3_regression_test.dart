import 'dart:convert';
import 'dart:typed_data';
import 'dart:ui';

import 'package:flutter_test/flutter_test.dart';
import 'package:opendisplay_studio/src/android/mirror_dispatcher.dart';
import 'package:opendisplay_studio/src/android/mirror_rules.dart';
import 'package:opendisplay_studio/src/android/notification_mirror_bridge.dart';
import 'package:opendisplay_studio/src/android/widget_layout_composer.dart';
import 'package:opendisplay_studio/src/ble/remembered_device_store.dart';
import 'package:opendisplay_studio/src/ble/universal_ble_adapter.dart';
import 'package:opendisplay_studio/src/mock/studio_mocks.dart';
import 'package:opendisplay_studio/src/rust/ble.dart' as frb_ble;

class _InMemoryPersistence extends MirrorRulePersistence {
  String? _json;

  @override
  Future<String?> loadJson() async => _json;

  @override
  Future<void> saveJson(String json) async {
    _json = json;
  }

  @override
  Future<MirrorDemandInboxSnapshot?> readDemandInbox() async => null;

  @override
  Future<void> ackDemandInbox({
    required String epoch,
    required Map<String, int> ackedEntries,
    required int ackedRescanEventNumber,
  }) async {}
}

class _InMemoryDeviceStore implements RememberedDeviceStore {
  _InMemoryDeviceStore(this._json);
  String? _json;

  @override
  Future<String?> loadJson() async => _json;

  @override
  Future<void> saveJson(String json) async {
    _json = json;
  }
}

class _StubBleDriver implements BlePlatformDriver {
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
  Future<BleAdapterStatus> ensureReady({bool requestPermissions = true}) async =>
      BleAdapterStatus.ready;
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
    serviceUuid: '00002446-0000-1000-8000-00805f9b34fb',
    characteristicUuid: '00002446-0000-1000-8000-00805f9b34fb',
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

class _RecordingBleController extends BleBridgeController {
  _RecordingBleController({required super.driver, required super.store});

  int uploadCount = 0;

  @override
  Future<frb_ble.BleSessionReport?> sendTestPattern({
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
    uploadCount++;
    return frb_ble.BleSessionReport(
      jobId: BigInt.from(uploadCount),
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

Future<Uint8List> _make400x400RemoteView({required bool drawBlackRect}) async {
  final recorder = PictureRecorder();
  final canvas = Canvas(recorder);
  canvas.drawColor(const Color(0xffffffff), BlendMode.src);
  if (drawBlackRect) {
    canvas.drawRect(
      const Rect.fromLTWH(32, 80, 24, 80),
      Paint()..color = const Color(0xff000000),
    );
  }
  final image = await recorder.endRecording().toImage(400, 400);
  final bytes = await image.toByteData(format: ImageByteFormat.png);
  image.dispose();
  return bytes!.buffer.asUint8List();
}

void main() {
  TestWidgetsFlutterBinding.ensureInitialized();

  group('M1 target-space watch-region geometry across aspect ratios', () {
    test(
      'detects change on both 800x480 and 400x300 targets and suppresses unchanged control',
      () async {
        const region = WatchRegion(left: 0.21, right: 0.36, top: 0, bottom: 1);
        const notif = CapturedNotification(
          key: 'k-m1',
          packageName: 'com.dexcom.g7',
          appLabel: 'Dexcom',
          title: '',
          text: '',
          subText: '',
          postTimeMs: 1,
          hasRemoteView: true,
          expectsRemoteView: true,
        );
        final pngBlank = await _make400x400RemoteView(drawBlackRect: false);
        final pngChanged = await _make400x400RemoteView(drawBlackRect: true);

        for (final (w, h) in const [(800, 480), (400, 300)]) {
          final renderedBlank1 = await renderNotificationCardPng(
            notif,
            width: w,
            height: h,
            privacyFilter: MirrorPrivacyFilter.full,
            assets: NotificationAssets(remoteViewPng: pngBlank),
          );
          final renderedBlank2 = await renderNotificationCardPng(
            notif,
            width: w,
            height: h,
            privacyFilter: MirrorPrivacyFilter.full,
            assets: NotificationAssets(remoteViewPng: pngBlank),
          );
          final renderedChanged = await renderNotificationCardPng(
            notif,
            width: w,
            height: h,
            privacyFilter: MirrorPrivacyFilter.full,
            assets: NotificationAssets(remoteViewPng: pngChanged),
          );

          final sigBlank1 =
              (await inspectRenderedMirrorFrame(
                renderedBlank1,
                watchRegion: region,
              )).signature;
          final sigBlank2 =
              (await inspectRenderedMirrorFrame(
                renderedBlank2,
                watchRegion: region,
              )).signature;
          final sigChanged =
              (await inspectRenderedMirrorFrame(
                renderedChanged,
                watchRegion: region,
              )).signature;

          expect(sigBlank1, sigBlank2, reason: 'unchanged control for ${w}x$h');
          expect(
            sigBlank1,
            isNot(sigChanged),
            reason: 'changed reading must be detected in target space for ${w}x$h',
          );
        }
      },
    );
  });

  group('M3 missing RemoteViews retry, recapture recovery, and exhaustion', () {
    test(
      'defers with zero uploads on failed inflation, delivers once on recapture, and stops when exhausted',
      () async {
        final ruleStore = MirrorRuleStore(persistence: _InMemoryPersistence());
        final layoutStore = WidgetLayoutStore(mirrorRuleStore: ruleStore);
        await ruleStore.savePolicy(
          const MirrorPolicy(
            notificationsEnabled: true,
            privacyFilter: MirrorPrivacyFilter.full,
          ),
        );
        await ruleStore.upsert(
          MirrorRule(
            id: MirrorRule.notificationId('com.dexcom.g7'),
            kind: MirrorRuleKind.notification,
            sourceId: 'com.dexcom.g7',
            label: 'Dexcom',
            targetDeviceKeys: const ['ble:AA:BB:CC:DD:EE:01'],
            privacyFilter: MirrorPrivacyFilter.full,
            minIntervalSeconds: 0,
            enabled: true,
          ),
        );

        final ble = _RecordingBleController(
          driver: _StubBleDriver(),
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

        final healthyPng = await _make400x400RemoteView(drawBlackRect: true);

        // 1. Failed inflation: expectsRemoteView=true, hasRemoteView=false, not exhausted.
        var snapshot = const [
          CapturedNotification(
            key: 'k-m3',
            packageName: 'com.dexcom.g7',
            appLabel: 'Dexcom',
            title: 'BG',
            text: '110',
            subText: '',
            postTimeMs: 1000,
            expectsRemoteView: true,
            hasRemoteView: false,
            remoteViewRecaptureExhausted: false,
          ),
        ];

        final dispatcher = MirrorDispatcher(
          ble: ble,
          ruleStore: ruleStore,
          layoutStore: layoutStore,
          getCapturedNotifications: () async => snapshot,
          getNotificationAssets: (_) async =>
              snapshot.first.hasRemoteView
                  ? NotificationAssets(remoteViewPng: healthyPng)
                  : null,
          captureWidgetSnapshot: ({
            required int appWidgetId,
            required int width,
            required int height,
            required double scaleFactor,
            required double targetDensity,
          }) async => null,
        );

        final run1 = await dispatcher.dispatchDue();
        expect(ble.uploadCount, 0);
        expect(run1.sent, 0);
        expect(run1.skipped, 1);
        expect(run1.nextPendingDelayMs, isNotNull);
        expect(run1.nextPendingDelayMs!, lessThanOrEqualTo(5000));

        // 2. Bounded recapture succeeds without any second post -> single delivery.
        snapshot = const [
          CapturedNotification(
            key: 'k-m3',
            packageName: 'com.dexcom.g7',
            appLabel: 'Dexcom',
            title: 'BG',
            text: '110',
            subText: '',
            postTimeMs: 1000,
            expectsRemoteView: true,
            hasRemoteView: true,
            remoteViewRecaptureExhausted: false,
          ),
        ];

        final run2 = await dispatcher.dispatchDue();
        expect(ble.uploadCount, 1);
        expect(run2.sent, 1);

        // 3. Exhausted recapture: zero uploads and no forced 5s retry spin.
        final parsed = CapturedNotification.fromMap(const {
          'key': 'k-exhausted',
          'packageName': 'com.dexcom.g7',
          'appLabel': 'Dexcom',
          'title': '',
          'text': '',
          'subText': '',
          'postTimeMs': 2000,
          'expectsRemoteView': true,
          'hasRemoteView': false,
          'remoteViewRecaptureExhausted': true,
        });
        expect(parsed.remoteViewRecaptureExhausted, isTrue);
        snapshot = [parsed];

        final run3 = await dispatcher.dispatchDue();
        expect(ble.uploadCount, 1);
        expect(run3.sent, 0);
        expect(run3.nextPendingDelayMs, isNull);

        ble.dispose();
        layoutStore.dispose();
        ruleStore.dispose();
      },
    );
  });
}
