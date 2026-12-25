import 'dart:async';
import 'dart:typed_data';

import 'package:flutter_test/flutter_test.dart';
import 'package:opendisplay_studio/src/android/foreground_mirror_scheduler.dart';
import 'package:opendisplay_studio/src/android/mirror_dispatcher.dart';
import 'package:opendisplay_studio/src/android/mirror_policy_editor.dart';
import 'package:opendisplay_studio/src/android/mirror_rules.dart';
import 'package:opendisplay_studio/src/android/widget_layout_composer.dart';
import 'package:opendisplay_studio/src/ble/remembered_device_store.dart';
import 'package:opendisplay_studio/src/ble/universal_ble_adapter.dart';
import 'package:opendisplay_studio/src/mock/studio_mocks.dart';
import 'package:opendisplay_studio/src/rust/ble.dart' as frb_ble;
import 'package:opendisplay_studio/src/shell/preview_image_cache.dart';

class _FailedBootstrapPersistence extends MirrorRulePersistence {
  @override
  Future<MirrorBootstrapResult> loadBootstrap() async =>
      const MirrorBootstrapResult.error('bootstrap failed');

  @override
  Future<String?> loadJson() async => null;

  @override
  Future<void> saveJson(String json) async {}
}

class _StubBleDriver implements BlePlatformDriver {
  final _availCtrl = StreamController<BleAdapterStatus>.broadcast();
  final _scanCtrl = StreamController<BlePlatformAdv>.broadcast();

  @override
  Stream<BleAdapterStatus> get availabilityStream => _availCtrl.stream;

  @override
  Stream<BlePlatformAdv> get scanStream => _scanCtrl.stream;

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

class _FakeTimer implements MirrorTimerHandle {
  _FakeTimer(this.delay, this.callback);

  final Duration delay;
  final void Function() callback;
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

void main() {
  test(
    'OD-161 review: failed-closed MirrorRuleStore fails closed on validateClaim and rejects mutations so MirrorPolicyEditor reverts UI',
    () async {
      final store = MirrorRuleStore(persistence: _FailedBootstrapPersistence());
      // Before load(), default cached policy and validateClaim are fail-closed.
      expect(store.currentPolicy.notificationsEnabled, isFalse);
      expect(store.currentPolicy.widgetsEnabled, isFalse);
      expect(store.currentPolicy.privacyFilter, MirrorPrivacyFilter.icon);
      expect(await store.validateClaim(1), isFalse);

      await store.load();
      expect(store.isFailedClosed, isTrue);
      expect(await store.validateClaim(1), isFalse);
      await store.savePolicy(
        const MirrorPolicy(
          notificationsEnabled: true,
          widgetsEnabled: true,
          privacyFilter: MirrorPrivacyFilter.full,
        ),
      );
      expect(store.currentPolicy.notificationsEnabled, isFalse);
      await store.saveBoard('default', const {
        'id': 'default',
        'items': <Object>[],
      });
      expect(store.committedBoardsJson, isEmpty);

      // MirrorPolicyEditor reverts optimistic UI edits when the store rejects savePolicy.
      final mocks = StudioMockStore();
      final editor = MirrorPolicyEditor(
        ruleStore: store,
        mocks: mocks,
        onChanged: () {},
      );
      await editor.loadPersistedPolicy();
      expect(mocks.mirrorNotificationsEnabled, isFalse);

      mocks.setMirrorNotificationsEnabled(true);
      editor.onMocksChanged();
      await Future<void>.delayed(const Duration(milliseconds: 20));
      expect(mocks.mirrorNotificationsEnabled, isFalse);
      expect(editor.hasPendingSave, isFalse);
    },
  );

  test(
    'OD-161 review: MirrorDispatcher fails closed when ruleStore bootstrap fails even if getLivePolicy is optimistic',
    () async {
      final store = MirrorRuleStore(persistence: _FailedBootstrapPersistence());
      final layoutStore = WidgetLayoutStore(mirrorRuleStore: store);
      final ble = BleBridgeController(
        driver: _StubBleDriver(),
        simulated: true,
      );
      addTearDown(() {
        ble.dispose();
        store.dispose();
        layoutStore.dispose();
      });

      var notifFetchCalls = 0;
      final dispatcher = MirrorDispatcher(
        ble: ble,
        ruleStore: store,
        layoutStore: layoutStore,
        getLivePolicy: () => const MirrorPolicy(
          notificationsEnabled: true,
          widgetsEnabled: true,
          privacyFilter: MirrorPrivacyFilter.full,
        ),
        getCapturedNotifications: () async {
          notifFetchCalls += 1;
          return const [];
        },
        getNotificationAssets: (_) async => null,
        captureWidgetSnapshot: ({
          required appWidgetId,
          required width,
          required height,
          required scaleFactor,
          required targetDensity,
        }) async => null,
      );

      final report = await dispatcher.dispatchDue(force: true);
      expect(report.sent, 0);
      expect(notifFetchCalls, 0);
      expect(store.isFailedClosed, isTrue);
    },
  );

  test(
    'OD-161 review: ForegroundMirrorScheduler preserves Duration.zero follow-up requested mid-run',
    () async {
      var now = DateTime.utc(2026, 12, 25, 12);
      final timers = <_FakeTimer>[];
      final runCompleter = Completer<int?>();
      var runs = 0;

      final scheduler = ForegroundMirrorScheduler(
        clock: () => now,
        timerFactory: (delay, cb) {
          final t = _FakeTimer(delay, cb);
          timers.add(t);
          return t;
        },
        onRunRequested: () {
          runs += 1;
          if (runs == 1) return runCompleter.future;
          return Future<int?>.value(null);
        },
      );

      scheduler.requestDebounced(delay: const Duration(milliseconds: 200));
      expect(timers.single.delay, const Duration(milliseconds: 200));
      timers.removeAt(0).fire();
      expect(scheduler.isRunning, isTrue);

      // Immediate foreground work signal arrives mid-send.
      scheduler.requestDebounced(delay: Duration.zero);
      runCompleter.complete(null);
      await Future<void>.delayed(Duration.zero);

      expect(timers, hasLength(1));
      expect(
        timers.single.delay,
        Duration.zero,
        reason: 'Mid-run Duration.zero wake must not degrade to 1200ms debounce',
      );
      scheduler.dispose();
    },
  );

  test(
    'OD-161 review: DeviceRegistry blocks alias writes on readOnlyMembership, updates DHCP LAN IPs in place, and persists powerModeWire changes',
    () async {
      var now = DateTime.utc(2026, 12, 25, 15);
      final backingStore = SessionOnlyDeviceStore();

      final rw = DeviceRegistry(store: backingStore, clock: () => now);
      await rw.load();
      final claim = await rw.execute(
        const ClaimTargetCommand(
          deviceKey: 'AA:BB:CC:DD:EE:11',
          hardwareId: 'AA:BB:CC:DD:EE:11',
        ),
      );
      expect(claim.committed, isTrue);

      // Read-only headless registry rejects RecordVerifiedAliasCommand.
      final ro = DeviceRegistry(
        store: backingStore,
        clock: () => now,
        readOnlyMembership: true,
      );
      await ro.load();
      final roAlias = await ro.execute(
        RecordVerifiedAliasCommand(
          deviceKey: 'lan:AA:BB:CC:DD:EE:11',
          hardwareId: 'AA:BB:CC:DD:EE:11',
          route: VerifiedRouteBinding(
            kind: RegistryRouteKind.lan,
            address: 'lan:AA:BB:CC:DD:EE:11',
            lanEndpoint: LanEndpoint.tryParse('192.168.88.10', 2446),
          ),
        ),
      );
      expect(roAlias.committed, isFalse);
      expect(roAlias.error?.code, RegistryErrorCode.readOnly);

      // Initial LAN IP recorded, then DHCP rotates .10 -> .99.
      expect(
        (await rw.execute(
          RecordVerifiedAliasCommand(
            deviceKey: 'lan:AA:BB:CC:DD:EE:11',
            hardwareId: 'AA:BB:CC:DD:EE:11',
            route: VerifiedRouteBinding(
              kind: RegistryRouteKind.lan,
              address: 'lan:AA:BB:CC:DD:EE:11',
              lanEndpoint: LanEndpoint.tryParse('192.168.88.10', 2446),
            ),
          ),
        )).committed,
        isTrue,
      );

      // Live observation on .42 wins immediately even before alias route updates.
      final lanGen = rw.beginLanDiscovery();
      rw.recordLanObservation(
        lanGeneration: lanGen,
        deviceKey: 'lan:AA:BB:CC:DD:EE:11',
        endpoint: LanEndpoint.tryParse('192.168.88.42', 2446)!,
        localName: 'Office',
        hardwareId: 'AA:BB:CC:DD:EE:11',
      );
      expect(
        rw.lanEndpointFor('AA:BB:CC:DD:EE:11'),
        LanEndpoint.tryParse('192.168.88.42', 2446),
      );

      // Updating verified route to .99 replaces .10 in-place (no unbounded list growth).
      expect(
        (await rw.execute(
          RecordVerifiedAliasCommand(
            deviceKey: 'lan:AA:BB:CC:DD:EE:11',
            hardwareId: 'AA:BB:CC:DD:EE:11',
            route: VerifiedRouteBinding(
              kind: RegistryRouteKind.lan,
              address: 'lan:AA:BB:CC:DD:EE:11',
              lanEndpoint: LanEndpoint.tryParse('192.168.88.99', 2446),
            ),
          ),
        )).committed,
        isTrue,
      );
      final target = rw.snapshot.targets.single;
      final lanRoutes = target.verifiedRoutes
          .where((r) => r.kind == RegistryRouteKind.lan)
          .toList();
      expect(lanRoutes, hasLength(1));
      expect(
        lanRoutes.single.lanEndpoint,
        LanEndpoint.tryParse('192.168.88.99', 2446),
      );

      // After live observation expires (10 min later), offline fallback uses .99 (never .10).
      now = now.add(const Duration(minutes: 10));
      expect(
        rw.lanEndpointFor('AA:BB:CC:DD:EE:11'),
        LanEndpoint.tryParse('192.168.88.99', 2446),
      );

      // Probed config change in powerModeWire / capacityEstimatorWire is persisted (not rejected as 'unchanged').
      const cfgBattery = frb_ble.ProbedDisplayConfig(
        deviceKey: 'AA:BB:CC:DD:EE:11',
        configReadOk: true,
        panelWidth: 800,
        panelHeight: 480,
        colorSchemeWire: 0,
        hasCalibration: false,
        driveModes: [],
        activeWidthMm: 163,
        activeHeightMm: 98,
        screenDiagonalTenthsInch: 75,
        displayCount: 1,
        capacityEstimatorWire: 1,
        powerModeWire: 2,
      );
      final p1 = await rw.execute(
        ApplyProbeMetadataCommand(
          deviceKey: 'AA:BB:CC:DD:EE:11',
          expectedMembershipGeneration: claim.membershipGeneration!,
          config: cfgBattery,
        ),
      );
      expect(p1.committed, isTrue);

      final cfgUsb = frb_ble.ProbedDisplayConfig(
        deviceKey: 'AA:BB:CC:DD:EE:11',
        configReadOk: true,
        panelWidth: 800,
        panelHeight: 480,
        colorSchemeWire: 0,
        hasCalibration: false,
        driveModes: const [],
        activeWidthMm: 163,
        activeHeightMm: 98,
        screenDiagonalTenthsInch: 75,
        displayCount: 1,
        capacityEstimatorWire: 2,
        powerModeWire: 1,
      );
      final p2 = await rw.execute(
        ApplyProbeMetadataCommand(
          deviceKey: 'AA:BB:CC:DD:EE:11',
          expectedMembershipGeneration: claim.membershipGeneration!,
          config: cfgUsb,
        ),
      );
      expect(p2.committed, isTrue);
      expect(rw.cachedConfigFor('AA:BB:CC:DD:EE:11')?.powerModeWire, 1);
      expect(rw.cachedConfigFor('AA:BB:CC:DD:EE:11')?.capacityEstimatorWire, 2);
    },
  );

  test(
    'OD-161 review: BleBridgeController serializes sync claimTag before async forgetTag and suppresses duplicate PreviewImageSlot decodes',
    () async {
      final ble = BleBridgeController(
        driver: _StubBleDriver(),
        simulated: true,
      );
      addTearDown(ble.dispose);
      await ble.loadRememberedDevices();

      // Sync claimTag followed immediately by async forgetTag must execute FIFO,
      // leaving the target forgotten rather than resurrected by a delayed claim.
      ble.claimTag('AA:BB:CC:DD:EE:88');
      expect(ble.isClaimed('AA:BB:CC:DD:EE:88'), isTrue);
      final forgetRes = await ble.forgetTag('AA:BB:CC:DD:EE:88');
      expect(forgetRes.committed, isTrue);
      expect(ble.isClaimed('AA:BB:CC:DD:EE:88'), isFalse);
      expect(ble.isRemembered('AA:BB:CC:DD:EE:88'), isFalse);

      // PreviewImageSlot ignores duplicate update() calls while the same generation is already decoding.
      var decodeCalls = 0;
      final slot = PreviewImageSlot(
        onUpdated: () {},
        decoder: (pixels, w, h, onDecoded) {
          decodeCalls += 1;
          // Stay in-flight without completing yet.
        },
      );
      addTearDown(slot.dispose);

      final px = Uint8List(16);
      slot.update(
        pixels: px,
        width: 2,
        height: 2,
        generation: BigInt.from(5),
        currentSourceGeneration: () => BigInt.from(5),
      );
      slot.update(
        pixels: px,
        width: 2,
        height: 2,
        generation: BigInt.from(5),
        currentSourceGeneration: () => BigInt.from(5),
      );
      expect(decodeCalls, 1);
    },
  );
}
