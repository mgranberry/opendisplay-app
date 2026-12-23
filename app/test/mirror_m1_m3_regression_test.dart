import 'dart:async';
import 'dart:convert';
import 'dart:typed_data';
import 'dart:ui';

import 'package:flutter_test/flutter_test.dart';
import 'package:opendisplay_studio/src/android/android_mirror_feature.dart';
import 'package:opendisplay_studio/src/android/mirror_dispatcher.dart';
import 'package:opendisplay_studio/src/android/mirror_rules.dart';
import 'package:opendisplay_studio/src/android/notification_mirror_bridge.dart';
import 'package:opendisplay_studio/src/android/widget_layout_composer.dart';
import 'package:opendisplay_studio/src/ble/remembered_device_store.dart';
import 'package:opendisplay_studio/src/ble/universal_ble_adapter.dart';
import 'package:opendisplay_studio/src/mock/studio_mocks.dart';
import 'package:opendisplay_studio/src/rust/ble.dart' as frb_ble;
import 'package:opendisplay_studio/src/rust/lab.dart' as frb_lab;
import 'package:opendisplay_studio/src/shell/studio_capabilities.dart';
import 'support/rust_mirror_store_test_helper.dart';

class _InMemoryPersistence extends RustTestMirrorRulePersistence {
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
    double exposure = 1.0,
    double saturation = 1.0,
    double toneMapKnee = 0.0,
    bool autoContrast = false,
    double? gamma,
    double? shadowBoost,
    double? highlightCompress,
    double? vibrance,
    double? sharpen,
    int? mattePx,
    String trigger = 'foreground',
    String? labMethod,
    frb_lab.DitherLabParams? labParams,
  }) async {
    uploadCount++;
    return frb_ble.TransferSessionReport(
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
  setUpAll(ensureTestRustLib);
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

        // 2. Bounded recapture succeeds without any second post -> single delivery
        //    once the Rust store's 5s deferral window elapses.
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

        final run2 = await dispatcher.dispatchDue(force: true);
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

        final run3 = await dispatcher.dispatchDue(force: true);
        expect(ble.uploadCount, 1);
        expect(run3.sent, 0);
        expect(run3.nextPendingDelayMs, isNull);

        ble.dispose();
        layoutStore.dispose();
        ruleStore.dispose();
      },
    );

    test(
      'M3a: AndroidMirrorFeature foreground retry fetches live native notifications without stream event',
      () async {
        final healthyPng = await _make400x400RemoteView(drawBlackRect: true);
        final driver = _ControllableNotificationDriver(
          initial: const [
            CapturedNotification(
              key: 'k-fg',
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
          assets: {'k-fg': NotificationAssets(remoteViewPng: healthyPng)},
        );

        final ruleStore = MirrorRuleStore(persistence: _InMemoryPersistence());
        await ruleStore.load();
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

        final mocks = StudioMockStore()
          ..setMirrorNotificationsEnabled(true)
          ..setPrivacyFilter(MirrorPrivacyFilter.full);

        final feature = AndroidMirrorFeature(
          capabilities: const StudioCapabilities.android(),
          ble: ble,
          mocks: mocks,
          resolveDimensions: () => (width: 800, height: 480),
          resolveDisplayMetrics: () =>
              const DisplayMetricsSpec(panelWidth: 800, panelHeight: 480),
          onShowSnack: (_) {},
          createNotificationDriver: () => driver,
          createRuleStore: () => ruleStore,
          queryBackgroundStatus: () async => const {},
          enableForegroundScheduler: false,
        );
        feature.start();
        await Future<void>.delayed(const Duration(milliseconds: 20));
        final readsAfterInit = driver.fetchCount;

        // First foreground dispatch sees missing RemoteViews -> defers 5s, zero uploads.
        final r1 = await feature.runDueAutoMirrorRules();
        expect(driver.fetchCount, greaterThan(readsAfterInit));
        expect(ble.uploadCount, 0);
        expect(r1?.nextPendingDelayMs, inInclusiveRange(4900, 5000));

        // Next native fetch returns healthy recaptured data with NO stream event!
        final readsBeforeRetry = driver.fetchCount;
        driver.nextSnapshot = const [
          CapturedNotification(
            key: 'k-fg',
            packageName: 'com.dexcom.g7',
            appLabel: 'Dexcom',
            title: '',
            text: '',
            subText: '',
            postTimeMs: 1000,
            expectsRemoteView: true,
            hasRemoteView: true,
          ),
        ];

        final r2 = await feature.runDueAutoMirrorRules(force: true);
        expect(driver.fetchCount, greaterThan(readsBeforeRetry));
        expect(ble.uploadCount, 1);
        expect(r2?.sent, 1);
        expect(r2?.nextPendingDelayMs, isNull);

        feature.dispose();
        ble.dispose();
      },
    );

    test(
      'M3b: layout rule stops 5s retries after exhausted RemoteViews without uploading incomplete board, and delivers on healthy repost',
      () async {
        final ruleStore = MirrorRuleStore(persistence: _InMemoryPersistence());
        final layoutStore = WidgetLayoutStore(mirrorRuleStore: ruleStore);
        await ruleStore.savePolicy(
          const MirrorPolicy(
            notificationsEnabled: true,
            widgetsEnabled: true,
            privacyFilter: MirrorPrivacyFilter.full,
          ),
        );
        await layoutStore.load();
        final board = WidgetLayoutBoard(
          id: 'default',
          name: 'Default',
          items: const [
            WidgetLayoutItem(
              id: 'n1',
              kind: LayoutItemKind.notification,
              sourceId: 'com.dexcom.g7',
              label: 'Dexcom',
              x: 0,
              y: 0,
              w: 0.5,
              h: 1.0,
              privacyFilter: MirrorPrivacyFilter.full,
            ),
            WidgetLayoutItem(
              id: 'w1',
              kind: LayoutItemKind.widget,
              sourceId: '42',
              label: 'Clock',
              x: 0.5,
              y: 0,
              w: 0.5,
              h: 1.0,
            ),
          ],
        );
        await layoutStore.saveBoard(board);
        await ruleStore.upsert(
          MirrorRule(
            id: MirrorRule.layoutId(board.id),
            kind: MirrorRuleKind.layout,
            sourceId: board.id,
            label: 'Default',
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
        var snapshot = const [
          CapturedNotification(
            key: 'k-layout-ex',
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
        ];

        final dispatcher = MirrorDispatcher(
          ble: ble,
          ruleStore: ruleStore,
          layoutStore: layoutStore,
          notificationsEnabled: true,
          widgetsEnabled: true,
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
          }) async => healthyPng, // Widget tile is healthy, notification tile exhausted!
        );

        // Exhausted notification tile on mixed board -> zero upload (no incomplete board!) and NO 5s retry!
        final r1 = await dispatcher.dispatchDue();
        expect(ble.uploadCount, 0);
        expect(r1.sent, 0);
        expect(r1.skipped, 1);
        expect(r1.nextPendingDelayMs, isNull);

        // Later healthy repost arrives -> full mixed board uploads once.
        snapshot = const [
          CapturedNotification(
            key: 'k-layout-ex',
            packageName: 'com.dexcom.g7',
            appLabel: 'Dexcom',
            title: '',
            text: '',
            subText: '',
            postTimeMs: 2000,
            expectsRemoteView: true,
            hasRemoteView: true,
            remoteViewRecaptureExhausted: false,
          ),
        ];
        final r2 = await dispatcher.dispatchDue();
        expect(ble.uploadCount, 1);
        expect(r2.sent, 1);

        ble.dispose();
        layoutStore.dispose();
        ruleStore.dispose();
      },
    );

    test(
      'M3b: terminal exhausted notification overrides transient sibling widget failure',
      () async {
        final ruleStore = MirrorRuleStore(persistence: _InMemoryPersistence());
        final layoutStore = WidgetLayoutStore(mirrorRuleStore: ruleStore);
        await ruleStore.savePolicy(
          const MirrorPolicy(
            notificationsEnabled: true,
            widgetsEnabled: true,
            privacyFilter: MirrorPrivacyFilter.full,
          ),
        );
        await layoutStore.load();
        final board = WidgetLayoutBoard(
          id: 'default',
          name: 'Default',
          items: const [
            WidgetLayoutItem(
              id: 'w1',
              kind: LayoutItemKind.widget,
              sourceId: '42',
              label: 'Clock',
              x: 0,
              y: 0,
              w: 0.5,
              h: 1.0,
            ),
            WidgetLayoutItem(
              id: 'n1',
              kind: LayoutItemKind.notification,
              sourceId: 'com.dexcom.g7',
              label: 'Dexcom',
              x: 0.5,
              y: 0,
              w: 0.5,
              h: 1.0,
              privacyFilter: MirrorPrivacyFilter.full,
            ),
          ],
        );
        await layoutStore.saveBoard(board);
        await ruleStore.upsert(
          MirrorRule(
            id: MirrorRule.layoutId(board.id),
            kind: MirrorRuleKind.layout,
            sourceId: board.id,
            label: 'Default',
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
        var widgetAvailable = false;
        var snapshot = const [
          CapturedNotification(
            key: 'k-layout-ex-mix',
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
        ];

        final dispatcher = MirrorDispatcher(
          ble: ble,
          ruleStore: ruleStore,
          layoutStore: layoutStore,
          notificationsEnabled: true,
          widgetsEnabled: true,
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
          }) async => widgetAvailable ? healthyPng : null,
        );

        // Both widget transient failure AND notification terminal exhaustion ->
        // terminal exhaustion wins: zero uploads and nextPendingDelayMs == null!
        final r1 = await dispatcher.dispatchDue();
        expect(ble.uploadCount, 0);
        expect(r1.sent, 0);
        expect(r1.skipped, 1);
        expect(r1.nextPendingDelayMs, isNull);

        // Both restored -> uploads complete board once.
        widgetAvailable = true;
        snapshot = const [
          CapturedNotification(
            key: 'k-layout-ex-mix',
            packageName: 'com.dexcom.g7',
            appLabel: 'Dexcom',
            title: '',
            text: '',
            subText: '',
            postTimeMs: 2000,
            expectsRemoteView: true,
            hasRemoteView: true,
            remoteViewRecaptureExhausted: false,
          ),
        ];
        final r2 = await dispatcher.dispatchDue();
        expect(ble.uploadCount, 1);
        expect(r2.sent, 1);

        ble.dispose();
        layoutStore.dispose();
        ruleStore.dispose();
      },
    );

    test(
      'M5: failed live notification read defers with zero uploads and recovers without new post',
      () async {
        final ruleStore = MirrorRuleStore(persistence: _InMemoryPersistence());
        final layoutStore = WidgetLayoutStore(mirrorRuleStore: ruleStore);
        await ruleStore.savePolicy(
          const MirrorPolicy(
            notificationsEnabled: true,
            widgetsEnabled: true,
            privacyFilter: MirrorPrivacyFilter.full,
          ),
        );
        await layoutStore.load();
        final board = WidgetLayoutBoard(
          id: 'default',
          name: 'Default',
          items: const [
            WidgetLayoutItem(
              id: 'w1',
              kind: LayoutItemKind.widget,
              sourceId: '42',
              label: 'Clock',
              x: 0,
              y: 0,
              w: 0.5,
              h: 1.0,
            ),
            WidgetLayoutItem(
              id: 'n1',
              kind: LayoutItemKind.notification,
              sourceId: 'com.dexcom.g7',
              label: 'Dexcom',
              x: 0.5,
              y: 0,
              w: 0.5,
              h: 1.0,
              privacyFilter: MirrorPrivacyFilter.full,
            ),
          ],
        );
        await layoutStore.saveBoard(board);
        await ruleStore.upsert(
          MirrorRule(
            id: MirrorRule.layoutId(board.id),
            kind: MirrorRuleKind.layout,
            sourceId: board.id,
            label: 'Default',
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
        var failRead = true;
        final dispatcher = MirrorDispatcher(
          ble: ble,
          ruleStore: ruleStore,
          layoutStore: layoutStore,
          notificationsEnabled: true,
          widgetsEnabled: true,
          getCapturedNotifications: () async {
            if (failRead) {
              throw const NotificationSnapshotUnavailableException(
                'simulated channel error',
              );
            }
            return const [
              CapturedNotification(
                key: 'k-m5',
                packageName: 'com.dexcom.g7',
                appLabel: 'Dexcom',
                title: '',
                text: '',
                subText: '',
                postTimeMs: 1000,
                expectsRemoteView: true,
                hasRemoteView: true,
              ),
            ];
          },
          getNotificationAssets: (_) async =>
              NotificationAssets(remoteViewPng: healthyPng),
          captureWidgetSnapshot: ({
            required int appWidgetId,
            required int width,
            required int height,
            required double scaleFactor,
            required double targetDensity,
          }) async => healthyPng,
        );

        // Channel failure -> zero uploads (must NOT upload widget-only board!)
        // and bounded 5s retry delay.
        final r1 = await dispatcher.dispatchDue();
        expect(ble.uploadCount, 0);
        expect(r1.sent, 0);
        expect(r1.skipped, 1);
        expect(r1.nextPendingDelayMs, inInclusiveRange(4900, 5000));

        // Channel recovers without another post -> complete board delivered once
        // when retried after the 5s deferral window.
        failRead = false;
        final r2 = await dispatcher.dispatchDue(force: true);
        expect(ble.uploadCount, 1);
        expect(r2.sent, 1);
        expect(r2.nextPendingDelayMs, isNull);

        ble.dispose();
        layoutStore.dispose();
        ruleStore.dispose();
      },
    );

    test(
      'M5: fetchLiveNotifications returns vetted snapshot even if clearCaptured emits empty list mid-flight',
      () async {
        const alert = CapturedNotification(
          key: '0|com.dexcom.g7|1|null|10123',
          packageName: 'com.dexcom.g7',
          appLabel: 'Dexcom',
          title: 'High',
          text: '210 mg/dL',
          subText: '',
          postTimeMs: 1000,
        );
        final fetchGate = Completer<void>();
        final driver = _ControllableNotificationDriver(
          initial: const [alert],
        );
        final controller = NotificationMirrorController(driver: driver);
        await controller.initialize();
        driver.beforeReturnGate = fetchGate;

        final liveFuture = controller.fetchLiveNotifications();
        // Simulate listener disconnect calling clearCaptured() -> pushes [] on
        // EventChannel while getCapturedNotifications() is returning [alert].
        driver.emitEvent(const []);
        await Future<void>.delayed(Duration.zero);
        fetchGate.complete();

        final got = await liveFuture;
        expect(got, hasLength(1));
        expect(got.single.key, alert.key);
        controller.dispose();
      },
    );
  });
}

class _ControllableNotificationDriver implements NotificationMirrorDriver {
  _ControllableNotificationDriver({
    required List<CapturedNotification> initial,
    this.assets = const {},
  }) : nextSnapshot = initial;

  List<CapturedNotification> nextSnapshot;
  final Map<String, NotificationAssets> assets;
  Completer<void>? beforeReturnGate;
  final StreamController<List<CapturedNotification>> _events =
      StreamController<List<CapturedNotification>>.broadcast();
  int fetchCount = 0;

  void emitEvent(List<CapturedNotification> items) {
    _events.add(items);
  }

  @override
  Future<bool> isAccessEnabled() async => true;

  @override
  Future<void> openAccessSettings() async {}

  @override
  Future<List<CapturedNotification>> getCapturedNotifications() async {
    fetchCount++;
    final snap = nextSnapshot;
    if (beforeReturnGate != null) {
      await beforeReturnGate!.future;
    }
    return snap;
  }

  @override
  Future<NotificationAssets?> getNotificationAssets(String key) async =>
      assets[key];

  @override
  Future<void> clearNotifications() async {
    nextSnapshot = const [];
  }

  @override
  Stream<List<CapturedNotification>> get notificationEvents => _events.stream;
}
