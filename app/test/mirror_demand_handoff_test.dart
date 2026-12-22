import 'dart:async';
import 'dart:convert';
import 'dart:typed_data';

import 'package:flutter_test/flutter_test.dart';
import 'package:opendisplay_studio/src/android/foreground_mirror_scheduler.dart';
import 'package:opendisplay_studio/src/android/mirror_dispatcher.dart';
import 'package:opendisplay_studio/src/android/mirror_rules.dart';
import 'package:opendisplay_studio/src/android/widget_layout_composer.dart';
import 'package:opendisplay_studio/src/ble/remembered_device_store.dart';
import 'package:opendisplay_studio/src/ble/universal_ble_adapter.dart';
import 'support/rust_mirror_store_test_helper.dart';

class _FakeClock {
  _FakeClock([DateTime? start]) : now = start ?? DateTime.utc(2026, 12, 20, 12);

  DateTime now;
  final List<_FakeTimer> _timers = [];

  MirrorTimerHandle createTimer(Duration delay, void Function() callback) {
    final t = _FakeTimer(now.add(delay), callback);
    _timers.add(t);
    return t;
  }

  void advance(Duration delta) {
    final target = now.add(delta);
    while (true) {
      _FakeTimer? next;
      for (final t in _timers) {
        if (!t.isActive) continue;
        if (!t.fireAt.isAfter(target)) {
          if (next == null || t.fireAt.isBefore(next.fireAt)) {
            next = t;
          }
        }
      }
      if (next == null) break;
      now = next.fireAt;
      next.fire();
    }
    now = target;
  }
}

class _FakeTimer implements MirrorTimerHandle {
  _FakeTimer(this.fireAt, this._callback);

  final DateTime fireAt;
  final void Function() _callback;
  bool _active = true;

  @override
  bool get isActive => _active;

  @override
  void cancel() => _active = false;

  void fire() {
    if (!_active) return;
    _active = false;
    _callback();
  }
}

void main() {
  setUpAll(ensureTestRustLib);
  TestWidgetsFlutterBinding.ensureInitialized();

  group('OD-146 ForegroundMirrorScheduler', () {
    test(
      'burst debounce coalesces at 1.2s, caps at 3s ceiling, and never postpones earlier hard deadline',
      () async {
        final clock = _FakeClock();
        var runs = 0;
        final scheduler = ForegroundMirrorScheduler(
          clock: () => clock.now,
          timerFactory: clock.createTimer,
          onRunRequested: () async {
            runs++;
            return null;
          },
        );

        // Hard deadline at +500ms; a subsequent 1200ms debounce MUST NOT postpone it!
        scheduler.scheduleHardDeadline(const Duration(milliseconds: 500));
        scheduler.requestDebounced();
        clock.advance(const Duration(milliseconds: 499));
        expect(runs, 0);
        clock.advance(const Duration(milliseconds: 1));
        await Future<void>.delayed(Duration.zero);
        expect(runs, 1);

        // Rapid burst every 800ms hits the 3s ceiling instead of starving forever.
        scheduler.requestDebounced(); // t=0 -> fire at 1200, ceiling at 3000
        clock.advance(const Duration(milliseconds: 800));
        scheduler.requestDebounced(); // t=800 -> fire at 2000
        clock.advance(const Duration(milliseconds: 800));
        scheduler.requestDebounced(); // t=1600 -> fire at 2800
        clock.advance(const Duration(milliseconds: 800));
        scheduler.requestDebounced(); // t=2400 -> capped at ceiling 3000!
        clock.advance(const Duration(milliseconds: 599));
        expect(runs, 1);
        clock.advance(const Duration(milliseconds: 1));
        await Future<void>.delayed(Duration.zero);
        expect(runs, 2);

        scheduler.dispose();
      },
    );

    test(
      'hide at 400ms cancels debounce timer and triggers native reconciliation; resume reconciles immediately',
      () async {
        final clock = _FakeClock();
        var runs = 0;
        var hideReconciles = 0;
        final scheduler = ForegroundMirrorScheduler(
          clock: () => clock.now,
          timerFactory: clock.createTimer,
          onRunRequested: () async {
            runs++;
            return null;
          },
          onHideReconcile: () => hideReconciles++,
        );

        scheduler.requestDebounced();
        clock.advance(const Duration(milliseconds: 400));
        scheduler.onHidden();
        expect(scheduler.hasActiveTimer, isFalse);
        expect(hideReconciles, 1);

        // Advancing past original 1.2s debounce does NOT fire while hidden.
        clock.advance(const Duration(seconds: 5));
        await Future<void>.delayed(Duration.zero);
        expect(runs, 0);

        // Resume triggers reconciliation even without a new feed event.
        scheduler.onResumed(settleDelay: const Duration(milliseconds: 200));
        clock.advance(const Duration(milliseconds: 200));
        await Future<void>.delayed(Duration.zero);
        expect(runs, 1);

        scheduler.dispose();
      },
    );

    test(
      'coalesces wake hints during active run and schedules returned hard deadline cleanly',
      () async {
        final clock = _FakeClock();
        final run1Done = Completer<int?>();
        var runCount = 0;
        final scheduler = ForegroundMirrorScheduler(
          clock: () => clock.now,
          timerFactory: clock.createTimer,
          onRunRequested: () async {
            runCount++;
            if (runCount == 1) return run1Done.future;
            return 5000; // Next hard deadline in 5s.
          },
        );

        scheduler.requestDebounced(delay: Duration.zero);
        clock.advance(Duration.zero);
        expect(runCount, 1);
        expect(scheduler.isRunning, isTrue);

        // Multiple posts arrive while run 1 is active -> coalesced into one rerun!
        scheduler.requestDebounced();
        scheduler.requestDebounced();
        run1Done.complete(null);
        await Future<void>.delayed(Duration.zero);

        expect(scheduler.hasActiveTimer, isTrue);
        clock.advance(const Duration(milliseconds: 1200));
        await Future<void>.delayed(Duration.zero);
        expect(runCount, 2);

        // Run 2 returned 5000ms hard deadline -> fires at +5s.
        clock.advance(const Duration(milliseconds: 4999));
        expect(runCount, 2);
        clock.advance(const Duration(milliseconds: 1));
        await Future<void>.delayed(Duration.zero);
        expect(runCount, 3);

        scheduler.dispose();
      },
    );
  });

  group('OD-146 Demand Inbox & Dispatcher Resilience', () {
    test(
      'importNativeDemandInbox never acknowledges inbox when Rust engine is inactive',
      () async {
        var ackCalls = 0;
        final persistence = _FakeInboxPersistence(
          snapshot: const MirrorDemandInboxSnapshot(
            epoch: 'e-1',
            entries: [
              MirrorDemandInboxEntry(
                packageName: 'com.dexcom.g7',
                changeKind: 'updated',
                eventNumber: 1,
              ),
            ],
          ),
          onAck: (_, _, _) => ackCalls++,
        );
        final store = MirrorRuleStore(
          persistence: _FailClosedInboxPersistence(
            snapshot: persistence.snapshot,
            onAck: persistence.onAck,
          ),
        );
        final imported = await store.importNativeDemandInbox();
        expect(imported, 0);
        expect(ackCalls, 0);
        store.dispose();
      },
    );

    test(
      'MirrorDispatcher defers with 5s retry floor on transient missing layout widget snapshot',
      () async {
        final persistence = _FakeInboxPersistence();
        final ruleStore = MirrorRuleStore(persistence: persistence);
        final layoutStore = WidgetLayoutStore(mirrorRuleStore: ruleStore);
        await layoutStore.saveBoard(
          WidgetLayoutBoard(
            id: 'b1',
            name: 'Home',
            items: const [
              WidgetLayoutItem(
                id: 'w1',
                kind: LayoutItemKind.widget,
                sourceId: '42',
                label: 'Clock',
                x: 0.0,
                y: 0.0,
                w: 0.5,
                h: 0.5,
              ),
            ],
          ),
        );
        await ruleStore.upsert(
          MirrorRule(
            id: MirrorRule.layoutId('b1'),
            kind: MirrorRuleKind.layout,
            sourceId: 'b1',
            label: 'Home',
            targetDeviceKeys: const ['ble:AA:BB:CC:DD:EE:01'],
            minIntervalSeconds: 60,
          ),
        );

        final ble = BleBridgeController(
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

        final dispatcher = MirrorDispatcher(
          ble: ble,
          ruleStore: ruleStore,
          layoutStore: layoutStore,
          getCapturedNotifications: () async => const [],
          getNotificationAssets: (_) async => null,
          captureWidgetSnapshot: ({
            required int appWidgetId,
            required int width,
            required int height,
            required double scaleFactor,
            required double targetDensity,
          }) async => null, // Simulate transient capture failure!
        );

        final report = await dispatcher.dispatchDue();
        expect(report.sent, 0);
        expect(report.skipped, 1);
        expect(report.nextPendingDelayMs, isNotNull);
        expect(report.nextPendingDelayMs!, lessThanOrEqualTo(5000));

        ble.dispose();
        layoutStore.dispose();
        ruleStore.dispose();
      },
    );
  });
}

class _FailClosedInboxPersistence extends MirrorRulePersistence {
  _FailClosedInboxPersistence({this.snapshot, this.onAck});
  final MirrorDemandInboxSnapshot? snapshot;
  final void Function(String epoch, Map<String, int> entries, int rescanEv)?
      onAck;
  @override
  Future<String?> loadJson() async => null;
  @override
  Future<void> saveJson(String json) async {}
  @override
  Future<MirrorBootstrapResult> loadBootstrap() async =>
      const MirrorBootstrapResult.error('unavailable');
  @override
  Future<MirrorDemandInboxSnapshot?> readDemandInbox() async => snapshot;
  @override
  Future<void> ackDemandInbox({
    required String epoch,
    required Map<String, int> ackedEntries,
    required int ackedRescanEventNumber,
  }) async {
    onAck?.call(epoch, ackedEntries, ackedRescanEventNumber);
  }
}

class _FakeInboxPersistence extends RustTestMirrorRulePersistence {
  _FakeInboxPersistence({this.snapshot, this.onAck});

  final MirrorDemandInboxSnapshot? snapshot;
  final void Function(String epoch, Map<String, int> entries, int rescanEv)?
      onAck;

  @override
  Future<MirrorDemandInboxSnapshot?> readDemandInbox() async => snapshot;

  @override
  Future<void> ackDemandInbox({
    required String epoch,
    required Map<String, int> ackedEntries,
    required int ackedRescanEventNumber,
  }) async {
    onAck?.call(epoch, ackedEntries, ackedRescanEventNumber);
  }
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
