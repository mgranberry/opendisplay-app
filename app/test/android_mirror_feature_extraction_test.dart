import 'dart:async';
import 'dart:convert';
import 'dart:io';
import 'dart:typed_data';

import 'package:flutter_test/flutter_test.dart';
import 'package:opendisplay_studio/src/android/android_mirror_feature.dart';
import 'package:opendisplay_studio/src/android/mirror_policy_editor.dart';
import 'package:opendisplay_studio/src/android/mirror_preview_cache.dart';
import 'package:opendisplay_studio/src/android/mirror_rules.dart';
import 'package:opendisplay_studio/src/android/notification_mirror_bridge.dart';
import 'package:opendisplay_studio/src/android/widget_layout_composer.dart';
import 'package:opendisplay_studio/src/ble/remembered_device_store.dart';
import 'package:opendisplay_studio/src/ble/universal_ble_adapter.dart';
import 'package:opendisplay_studio/src/mock/studio_mocks.dart';
import 'package:opendisplay_studio/src/shell/studio_capabilities.dart';

class _InMemoryDeviceStore implements RememberedDeviceStore {
  _InMemoryDeviceStore(this._raw);
  String? _raw;
  @override
  Future<String?> loadJson() async => _raw;
  @override
  Future<void> saveJson(String json) async => _raw = json;
}

class _InMemoryRulePersistence extends MirrorRulePersistence {
  String? _raw;
  @override
  Future<String?> loadJson() async => _raw;
  @override
  Future<void> saveJson(String json) async => _raw = json;
}

class _FakePolicyRuleStore extends MirrorRuleStore {
  _FakePolicyRuleStore({required this.persisted})
    : super(persistence: _InMemoryRulePersistence());

  MirrorPolicy persisted;
  final List<({MirrorPolicy policy, int? expectedGen})> saves = [];
  Completer<void>? blockNextSave;
  bool failNextSave = false;

  @override
  bool get isLoaded => true;

  @override
  int get policyGeneration => persisted.generation;

  @override
  MirrorPolicy get currentPolicy => persisted;

  @override
  Future<MirrorPolicy> loadPolicy() async => persisted;

  @override
  Future<void> savePolicy(
    MirrorPolicy policy, {
    int? expectedPolicyGeneration,
  }) async {
    saves.add((policy: policy, expectedGen: expectedPolicyGeneration));
    final blocker = blockNextSave;
    if (blocker != null) {
      blockNextSave = null;
      await blocker.future;
    }
    if (failNextSave) {
      failNextSave = false;
      throw StateError('stale_policy_generation');
    }
    persisted = policy.copyWith(generation: persisted.generation + 1);
  }
}

class _SlowAssetNotificationDriver implements NotificationMirrorDriver {
  _SlowAssetNotificationDriver({this.assetGate});

  Completer<NotificationAssets?>? assetGate;
  Completer<List<CapturedNotification>>? liveFetchGate;
  int liveFetchCount = 0;

  @override
  Future<bool> isAccessEnabled() async => true;

  @override
  Future<void> openAccessSettings() async {}

  @override
  Future<List<CapturedNotification>> getCapturedNotifications() async {
    liveFetchCount += 1;
    final gate = liveFetchGate;
    if (gate != null && !gate.isCompleted) {
      return gate.future;
    }
    return const [];
  }

  @override
  Future<void> clearNotifications() async {}

  @override
  Future<NotificationAssets?> getNotificationAssets(String key) async {
    final gate = assetGate;
    if (gate != null) return gate.future;
    return null;
  }

  @override
  Stream<List<CapturedNotification>> get notificationEvents =>
      const Stream.empty();
}

void main() {
  test(
    'OD-161 item 2: silent hydration emits zero saves and zero mock notifications',
    () async {
      final store = _FakePolicyRuleStore(
        persisted: const MirrorPolicy(
          notificationsEnabled: false,
          widgetsEnabled: true,
          privacyFilter: MirrorPrivacyFilter.icon,
          generation: 7,
        ),
      );
      final mocks = StudioMockStore();
      var mockNotifies = 0;
      mocks.addListener(() => mockNotifies += 1);
      var editorNotifies = 0;

      final editor = MirrorPolicyEditor(
        ruleStore: store,
        mocks: mocks,
        onChanged: () => editorNotifies += 1,
      );

      // Edits before hydration are ignored (never overwrite persisted policy).
      mocks.setPrivacyFilter(MirrorPrivacyFilter.sender);
      editor.onMocksChanged();
      expect(store.saves, isEmpty);

      mockNotifies = 0;
      await editor.loadPersistedPolicy();
      expect(editor.isHydrated, isTrue);
      expect(editor.editorPolicyGeneration, 7);
      expect(mocks.mirrorNotificationsEnabled, isFalse);
      expect(mocks.widgetMirrorEnabled, isTrue);
      expect(mocks.privacyFilter, MirrorPrivacyFilter.icon);
      expect(
        mockNotifies,
        0,
        reason: 'silent hydration must not trigger mock listener',
      );
      expect(
        store.saves,
        isEmpty,
        reason: 'opening persisted store must emit zero writes',
      );
      expect(editorNotifies, 1);

      editor.dispose();
      store.dispose();
    },
  );

  test(
    'OD-161 item 2: rapid edits serialize and stale-generation failure reloads persisted policy',
    () async {
      final store = _FakePolicyRuleStore(
        persisted: const MirrorPolicy(
          notificationsEnabled: true,
          widgetsEnabled: true,
          privacyFilter: MirrorPrivacyFilter.full,
          generation: 3,
        ),
      );
      final mocks = StudioMockStore();
      final editor = MirrorPolicyEditor(
        ruleStore: store,
        mocks: mocks,
        onChanged: () {},
      );
      await editor.loadPersistedPolicy();

      // Block first save and issue two rapid edits -> second coalesces until first finishes.
      final firstGate = Completer<void>();
      store.blockNextSave = firstGate;
      mocks.setPrivacyFilter(MirrorPrivacyFilter.sender);
      editor.onMocksChanged();
      expect(store.saves.length, 1);
      expect(store.saves.first.expectedGen, 3);

      mocks.setPrivacyFilter(MirrorPrivacyFilter.icon);
      editor.onMocksChanged();
      expect(store.saves.length, 1, reason: 'second edit must wait for first ack');

      firstGate.complete();
      await Future<void>.delayed(const Duration(milliseconds: 20));
      expect(store.saves.length, 2);
      expect(store.saves[1].expectedGen, 4);
      expect(editor.editorPolicyGeneration, 5);

      // Stale-generation rejection reloads authoritative persisted state.
      store.persisted = const MirrorPolicy(
        notificationsEnabled: false,
        widgetsEnabled: false,
        privacyFilter: MirrorPrivacyFilter.icon,
        generation: 9,
      );
      store.failNextSave = true;
      mocks.setPrivacyFilter(MirrorPrivacyFilter.full);
      editor.onMocksChanged();
      await Future<void>.delayed(const Duration(milliseconds: 20));
      expect(editor.editorPolicyGeneration, 9);
      expect(mocks.privacyFilter, MirrorPrivacyFilter.icon);
      expect(mocks.mirrorNotificationsEnabled, isFalse);

      editor.dispose();
      store.dispose();
    },
  );

  test(
    'OD-161 item 2: preview cache keys by revision+profile and drops in-flight render on disposal',
    () async {
      final assetGate = Completer<NotificationAssets?>();
      final driver = _SlowAssetNotificationDriver(assetGate: assetGate);
      final notifController = NotificationMirrorController(driver: driver);
      await notifController.initialize();
      final mocks = StudioMockStore();

      var dims = (width: 400, height: 300);
      final cache = MirrorPreviewCache(
        mocks: mocks,
        resolveDimensions: () => dims,
        resolveDisplayMetrics: () =>
            const DisplayMetricsSpec(panelWidth: 400, panelHeight: 300),
        notificationMirror: () => notifController,
        widgetMirror: () => null,
        widgetLayouts: () => null,
        onChanged: () {},
        onShowSnack: (_) {},
      );

      final itemV1 = CapturedNotification(
        key: 'k1',
        packageName: 'com.dexcom.g7',
        appLabel: 'Dexcom',
        title: '110',
        text: 'Steady',
        subText: '',
        postTimeMs: 1000,
        hasRemoteView: true,
        contentFingerprint: 'fp-v1',
      );
      final itemV2SameTimestamp = CapturedNotification(
        key: 'k1',
        packageName: 'com.dexcom.g7',
        appLabel: 'Dexcom',
        title: '112',
        text: 'Rising',
        subText: '',
        postTimeMs: 1000,
        hasRemoteView: true,
        contentFingerprint: 'fp-v2',
      );
      expect(
        cache.notifPreviewCacheKey(itemV1),
        isNot(cache.notifPreviewCacheKey(itemV2SameTimestamp)),
      );
      final keyBeforeResize = cache.notifPreviewCacheKey(itemV1);
      dims = (width: 800, height: 480);
      expect(cache.notifPreviewCacheKey(itemV1), isNot(keyBeforeResize));

      // Start preview render, then dispose before assets resolve -> must not cache.
      cache.ensureNotifCardPreview(itemV1);
      cache.dispose();
      assetGate.complete(
        NotificationAssets(remoteViewPng: Uint8List.fromList([1, 2, 3])),
      );
      await Future<void>.delayed(const Duration(milliseconds: 20));
      expect(cache.cachedNotifPreviewCount, 0);

      notifController.dispose();
    },
  );

  test(
    'OD-161 item 2: foreground signal arriving mid-send triggers one follow-up run',
    () async {
      final driver = _SlowAssetNotificationDriver();
      final workSignals = StreamController<void>.broadcast();
      final ble = BleBridgeController(
        driver: UniversalBlePlatformDriver(),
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
      final mocks = StudioMockStore();
      final store = _FakePolicyRuleStore(
        persisted: const MirrorPolicy(
          notificationsEnabled: true,
          widgetsEnabled: false,
          privacyFilter: MirrorPrivacyFilter.full,
          generation: 1,
        ),
      );
      await store.upsert(
        MirrorRule(
          id: 'notif:com.dexcom.g7',
          kind: MirrorRuleKind.notification,
          sourceId: 'com.dexcom.g7',
          label: 'Dexcom',
          targetDeviceKeys: const ['ble:AA:BB:CC:DD:EE:01'],
          minIntervalSeconds: 60,
          enabled: true,
        ),
      );
      await store.markPending('notif:com.dexcom.g7', const [
        'ble:AA:BB:CC:DD:EE:01',
      ]);

      final feature = AndroidMirrorFeature(
        capabilities: const StudioCapabilities(
          notificationMirror: true,
          widgetMirror: false,
        ),
        ble: ble,
        mocks: mocks,
        resolveDimensions: () => (width: 400, height: 300),
        resolveDisplayMetrics: () =>
            const DisplayMetricsSpec(panelWidth: 400, panelHeight: 300),
        onShowSnack: (_) {},
        createNotificationDriver: () => driver,
        injectedRuleStore: store,
        queryBackgroundStatus: () async => null,
        foregroundWorkSignals: workSignals.stream,
      );
      feature.start();
      await Future<void>.delayed(const Duration(milliseconds: 20));
      final baselineFetches = driver.liveFetchCount;
      final fetchGate = Completer<List<CapturedNotification>>();
      driver.liveFetchGate = fetchGate;

      // Start run #1 (blocks inside live notification fetch).
      final firstRun = feature.runDueAutoMirrorRules(force: true);
      await Future<void>.delayed(const Duration(milliseconds: 20));
      expect(driver.liveFetchCount, baselineFetches + 1);

      // Emit multiple foreground work signals while run #1 is mid-send.
      workSignals.add(null);
      workSignals.add(null);
      await Future<void>.delayed(const Duration(milliseconds: 10));
      expect(
        driver.liveFetchCount,
        baselineFetches + 1,
        reason: 'must not overlap active run',
      );

      // Finish run #1 -> schedules exactly one follow-up run.
      fetchGate.complete(const []);
      await firstRun;
      await Future<void>.delayed(const Duration(milliseconds: 80));
      expect(driver.liveFetchCount, baselineFetches + 2);

      feature.dispose();
      await workSignals.close();
      ble.dispose();
      store.dispose();
    },
  );

  test(
    'OD-161 item 2: policy editor and preview cache keep clean import boundaries',
    () {
      final policySrc =
          File('lib/src/android/mirror_policy_editor.dart').readAsStringSync();
      expect(policySrc, isNot(contains('mirror_preview_cache.dart')));
      expect(policySrc, isNot(contains('foreground_mirror_scheduler.dart')));
      expect(policySrc, isNot(contains('universal_ble_adapter.dart')));

      final previewSrc =
          File('lib/src/android/mirror_preview_cache.dart').readAsStringSync();
      expect(previewSrc, isNot(contains('mirror_policy_editor.dart')));
      expect(previewSrc, isNot(contains('foreground_mirror_scheduler.dart')));
      expect(previewSrc, isNot(contains('universal_ble_adapter.dart')));
    },
  );
}
